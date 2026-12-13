//! Path list files: how a shell extension hands a selection of any size to
//! `lighter --from-list <file>` (and, via `open_list`, to a running instance) without the
//! 32,767-character Windows command-line limit.
//!
//! # Format
//!
//! A list file is text with one path per line.
//!
//! - Encoding: UTF-8 (an initial UTF-8 BOM is skipped). A file starting with a UTF-16 BOM
//!   (`FF FE` or `FE FF`, as Windows PowerShell 5.1's `>` writes) is decoded as UTF-16.
//! - Lines end with LF or CRLF; the last line may lack one.
//! - Blank lines (empty or only ASCII whitespace) are skipped. Other lines are taken
//!   literally, leading and trailing spaces included; relative paths stay relative (the
//!   reader resolves them against its own working directory, like command-line arguments).
//!   A list handed to a running instance with `open_list` should therefore hold absolute
//!   paths; the shell extensions always write them that way.
//! - A line starting with `"` is a C-quoted path, as in git's `core.quotePath`: it must end
//!   with the closing `"` and may use the escapes `\\ \" \a \b \t \n \v \f \r` and `\ooo`
//!   (three octal digits, one byte). Writers use this for paths that start with `"`, contain
//!   a line break, are blank, or are not valid Unicode.
//! - The bytes of a line (after unquoting) are the path: raw bytes on Unix (so non-UTF-8 names
//!   work); on Windows they must be UTF-8, or WTF-8 for names holding unpaired surrogates.
//! - Rejected lines are reported, not silently dropped: a line containing NUL, an invalid
//!   quoted line, or (Windows) a line that is not UTF-8.
//! - Windows: `\\?\` extended-length paths are rewritten to the ordinary form when that names
//!   the same file (see [`crate::normalize_path`]).
//! - Files above [`MAX_LIST_LEN`] bytes are refused.
//!
//! # Batch files
//!
//! [`write`] creates `lighter-batch-<uuid>.list` in the temp directory (`%TEMP%`, `$TMPDIR`
//! or `/tmp`) atomically: the content goes to a private `.tmp` sibling that is renamed into
//! place, so a reader never sees a partial list. The consumer removes it after reading with
//! [`remove_batch_file`], which only ever deletes files with that exact name pattern, so a
//! hand-written list passed to `--from-list` is never deleted. [`sweep_stale`] removes batch
//! files a crashed consumer left behind.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::path::normalize_path;
use crate::{rand, wire_path};

/// Largest list file [`read`] accepts (256 MiB, about two million long paths).
pub const MAX_LIST_LEN: u64 = 256 * 1024 * 1024;

const BATCH_PREFIX: &str = "lighter-batch-";
const BATCH_SUFFIX: &str = ".list";
const PARTIAL_SUFFIX: &str = ".list.tmp";

/// The paths read from a list, plus the lines that could not be used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListContents {
    pub paths: Vec<PathBuf>,
    pub rejected: Vec<RejectedLine>,
}

/// A line that did not yield a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedLine {
    /// 1-based line number.
    pub line: usize,
    pub reason: RejectReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// The line contains a NUL character, which no file system allows in a path.
    Nul,
    /// The line is not valid UTF-8 (Windows only; Unix paths are bytes).
    InvalidUtf8,
    /// A line starting with `"` is not a well-formed quoted path.
    BadQuoting(&'static str),
}

impl fmt::Display for RejectedLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: ", self.line)?;
        match self.reason {
            RejectReason::Nul => f.write_str("contains a NUL character"),
            RejectReason::InvalidUtf8 => f.write_str("is not valid UTF-8 (save the list as UTF-8)"),
            RejectReason::BadQuoting(why) => write!(f, "bad quoted path: {why}"),
        }
    }
}

#[derive(Debug)]
pub enum ListFileError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// The file exceeds the size limit.
    TooLarge {
        path: PathBuf,
        len: u64,
        max: u64,
    },
    /// The file as a whole cannot be decoded (e.g. UTF-16 with an odd byte count).
    Malformed(String),
    /// A path handed to the writer cannot be stored (empty or containing NUL).
    InvalidPath {
        index: usize,
        reason: &'static str,
    },
}

impl fmt::Display for ListFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListFileError::Io { path, source } => write!(f, "list file {}: {source}", path.display()),
            ListFileError::TooLarge { path, len, max } => {
                write!(f, "list file {} is {len} bytes, above the {max}-byte limit", path.display())
            }
            ListFileError::Malformed(why) => write!(f, "malformed list file: {why}"),
            ListFileError::InvalidPath { index, reason } => write!(f, "path #{index} {reason}"),
        }
    }
}

impl std::error::Error for ListFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ListFileError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> ListFileError + '_ {
    move |source| ListFileError::Io { path: path.to_owned(), source }
}

/// Writes `paths` to a new batch file in the temp directory and returns its path.
pub fn write<I, P>(paths: I) -> Result<PathBuf, ListFileError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    write_in(&std::env::temp_dir(), paths)
}

/// Writes `paths` to a new batch file in `dir` and returns its path.
pub fn write_in<I, P>(dir: &Path, paths: I) -> Result<PathBuf, ListFileError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let (partial, file) = create_partial(dir)?;
    let result = fill(file, &partial, paths).and_then(|()| {
        let target = partial.with_extension("");
        // `with_extension("")` strips ".tmp", leaving "lighter-batch-<uuid>.list".
        fs::rename(&partial, &target).map_err(io_err(&target)).map(|()| target)
    });
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result
}

fn create_partial(dir: &Path) -> Result<(PathBuf, File), ListFileError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // create_new refuses existing names (and symlinks); a collision just picks a new name.
    for _ in 0..16 {
        let path = dir.join(format!("{BATCH_PREFIX}{}{PARTIAL_SUFFIX}", rand::uuid_v4()));
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ListFileError::Io { path, source: e }),
        }
    }
    Err(ListFileError::Io {
        path: dir.to_owned(),
        source: io::Error::new(io::ErrorKind::AlreadyExists, "could not pick an unused batch file name"),
    })
}

fn fill<I, P>(file: File, path: &Path, paths: I) -> Result<(), ListFileError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    // No fsync: the list is consumed right away by another process on this machine, and the
    // rename already guarantees readers see all of it or nothing.
    let mut out = BufWriter::with_capacity(256 * 1024, file);
    let mut line = Vec::new();
    for (index, p) in paths.into_iter().enumerate() {
        line.clear();
        encode_line(&mut line, p.as_ref().as_os_str(), index == 0)
            .map_err(|reason| ListFileError::InvalidPath { index, reason })?;
        out.write_all(&line).map_err(io_err(path))?;
    }
    out.flush().map_err(io_err(path))
}

/// Appends one path and its LF, quoting it when a literal line could not represent it.
fn encode_line(out: &mut Vec<u8>, path: &OsStr, first: bool) -> Result<(), &'static str> {
    let bytes = wire_path::to_bytes(path);
    if bytes.is_empty() {
        return Err("is empty");
    }
    if bytes.contains(&0) {
        return Err("contains a NUL character");
    }
    let needs_quoting = bytes[0] == b'"'
        || bytes.iter().any(|&b| b == b'\n' || b == b'\r')
        || bytes.iter().all(u8::is_ascii_whitespace)
        || (first && bytes.starts_with(b"\xEF\xBB\xBF"))
        || std::str::from_utf8(&bytes).is_err();
    if needs_quoting {
        quote(out, &bytes);
    } else {
        out.extend_from_slice(&bytes);
    }
    out.push(b'\n');
    Ok(())
}

fn quote(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '"' => out.extend_from_slice(b"\\\""),
                '\\' => out.extend_from_slice(b"\\\\"),
                '\t' => out.extend_from_slice(b"\\t"),
                '\n' => out.extend_from_slice(b"\\n"),
                '\r' => out.extend_from_slice(b"\\r"),
                c if c < ' ' || c == '\u{7f}' => octal(out, c as u8),
                c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        for &b in chunk.invalid() {
            octal(out, b);
        }
    }
    out.push(b'"');
}

fn octal(out: &mut Vec<u8>, b: u8) {
    out.extend_from_slice(&[b'\\', b'0' + (b >> 6), b'0' + ((b >> 3) & 7), b'0' + (b & 7)]);
}

/// Reads a list file (see the module docs for the format).
pub fn read(path: &Path) -> Result<ListContents, ListFileError> {
    read_with_limit(path, MAX_LIST_LEN)
}

/// [`read`] with a custom size limit.
pub fn read_with_limit(path: &Path, max_len: u64) -> Result<ListContents, ListFileError> {
    let file = File::open(path).map_err(io_err(path))?;
    let len = file.metadata().map_err(io_err(path))?.len();
    if len > max_len {
        return Err(ListFileError::TooLarge { path: path.to_owned(), len, max: max_len });
    }
    let mut bytes = Vec::with_capacity(len as usize);
    // The file may grow after the size check; never read past the limit.
    file.take(max_len + 1).read_to_end(&mut bytes).map_err(io_err(path))?;
    if bytes.len() as u64 > max_len {
        return Err(ListFileError::TooLarge { path: path.to_owned(), len: bytes.len() as u64, max: max_len });
    }
    parse(&bytes)
}

/// Parses list-file content already in memory (e.g. `lighter --from-list -` on stdin).
pub fn parse(bytes: &[u8]) -> Result<ListContents, ListFileError> {
    let text: Cow<'_, [u8]> = match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => Cow::Borrowed(rest),
        [0xFF, 0xFE, rest @ ..] => Cow::Owned(utf16_to_wtf8(rest, u16::from_le_bytes)?),
        [0xFE, 0xFF, rest @ ..] => Cow::Owned(utf16_to_wtf8(rest, u16::from_be_bytes)?),
        _ => Cow::Borrowed(bytes),
    };
    let mut contents = ListContents::default();
    for (index, line) in text.split(|&b| b == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match decode_line(line) {
            Ok(path) => contents.paths.push(path),
            Err(reason) => contents.rejected.push(RejectedLine { line: index + 1, reason }),
        }
    }
    Ok(contents)
}

fn decode_line(line: &[u8]) -> Result<PathBuf, RejectReason> {
    let bytes: Cow<'_, [u8]> = if line.first() == Some(&b'"') {
        Cow::Owned(unquote(line).map_err(RejectReason::BadQuoting)?)
    } else {
        Cow::Borrowed(line)
    };
    if bytes.contains(&0) {
        return Err(RejectReason::Nul);
    }
    if bytes.is_empty() {
        return Err(RejectReason::BadQuoting("empty path"));
    }
    wire_path::from_bytes(&bytes).map(normalize_path).map_err(|_| RejectReason::InvalidUtf8)
}

fn unquote(line: &[u8]) -> Result<Vec<u8>, &'static str> {
    let [b'"', inner @ .., b'"'] = line else {
        return Err("missing closing quote");
    };
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        let b = inner[i];
        i += 1;
        match b {
            b'"' => return Err("unescaped quote inside the path"),
            b'\\' => {
                // A backslash right before the last `"` escapes it: the quote never closes.
                let Some(&e) = inner.get(i) else {
                    return Err("missing closing quote");
                };
                i += 1;
                out.push(match e {
                    b'\\' => b'\\',
                    b'"' => b'"',
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0B,
                    b'f' => 0x0C,
                    b'r' => b'\r',
                    b'0'..=b'3' => {
                        let digits = inner.get(i..i + 2).ok_or("truncated octal escape")?;
                        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                            return Err("invalid octal escape");
                        }
                        i += 2;
                        ((e - b'0') << 6) | ((digits[0] - b'0') << 3) | (digits[1] - b'0')
                    }
                    _ => return Err("unknown escape"),
                });
            }
            _ => out.push(b),
        }
    }
    Ok(out)
}

/// Decodes UTF-16 into WTF-8 so unpaired surrogates survive to the platform decoder.
fn utf16_to_wtf8(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Result<Vec<u8>, ListFileError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(ListFileError::Malformed("UTF-16 content has an odd number of bytes (truncated file?)".into()));
    }
    let units = bytes.chunks_exact(2).map(|pair| unit([pair[0], pair[1]]));
    let mut out = Vec::with_capacity(bytes.len() / 2 * 3);
    for decoded in char::decode_utf16(units) {
        let cp = match decoded {
            Ok(c) => u32::from(c),
            Err(e) => u32::from(e.unpaired_surrogate()),
        };
        wire_path::push_wtf8(&mut out, cp);
    }
    Ok(out)
}

/// True if `path`'s file name has the batch-file pattern `lighter-batch-<uuid>.list`.
pub fn is_batch_file(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix(BATCH_PREFIX))
        .and_then(|rest| rest.strip_suffix(BATCH_SUFFIX))
        .is_some_and(rand::is_uuid)
}

/// Deletes `path` if it is a batch file (see [`is_batch_file`]). Returns whether it was
/// deleted; a file that is already gone is not an error.
pub fn remove_batch_file(path: &Path) -> io::Result<bool> {
    if !is_batch_file(path) {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Deletes batch files (and abandoned partial ones) in the temp directory that were last
/// modified more than `older_than` ago. Returns how many were removed. Best effort: a file
/// that cannot be removed (still open elsewhere, no permission) is skipped; only failing to
/// list the directory is an error.
pub fn sweep_stale(older_than: Duration) -> io::Result<usize> {
    sweep_stale_in(&std::env::temp_dir(), older_than)
}

/// [`sweep_stale`] for a specific directory.
pub fn sweep_stale_in(dir: &Path, older_than: Duration) -> io::Result<usize> {
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name.strip_prefix(BATCH_PREFIX) else { continue };
        let id = rest.strip_suffix(PARTIAL_SUFFIX).or_else(|| rest.strip_suffix(BATCH_SUFFIX));
        if !id.is_some_and(rand::is_uuid) {
            continue;
        }
        // symlink_metadata: never follow a link planted in a shared temp directory.
        let Ok(meta) = entry.path().symlink_metadata() else { continue };
        if !meta.file_type().is_file() {
            continue;
        }
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::uid(&meta) != crate::sys::unix::euid() {
            continue;
        }
        let age = meta.modified().ok().and_then(|m| now.duration_since(m).ok());
        if age.is_some_and(|age| age > older_than) && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(paths: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, p) in paths.iter().enumerate() {
            encode_line(&mut out, OsStr::new(p), i == 0).unwrap();
        }
        out
    }

    #[test]
    fn round_trips_unicode_paths_through_a_batch_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = [
            "/plain/a.png",
            "C:\\Users\\Zoë\\Pictures\\日本語 ファイル.jpg",
            "emoji 😀 name.pdf",
            "  leading and trailing spaces  ",
            "\"starts with a quote",
            "line\nbreak",
            "carriage\rreturn",
            "back\\slash \"mid\" quote",
            " ",
            "\u{FEFF}bom-like",
            "tab\tand\u{7f}del\u{1}ctl",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let file = write_in(dir.path(), &paths).unwrap();
        assert!(is_batch_file(&file), "{}", file.display());
        assert_eq!(file.parent(), Some(dir.path()));
        let contents = read(&file).unwrap();
        assert_eq!(contents.rejected, vec![]);
        assert_eq!(contents.paths, paths);
        // Nothing but the final file is left behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(remove_batch_file(&file).unwrap());
        assert!(!file.exists());
        assert!(!remove_batch_file(&file).unwrap());
    }

    #[test]
    fn writer_keeps_ordinary_paths_literal() {
        let out = lines(&["C:\\a b\\c.png", "/x/y", "über"]);
        assert_eq!(out, "C:\\a b\\c.png\n/x/y\nüber\n".as_bytes());
        assert_eq!(lines(&["a\"b"]), b"a\"b\n");
        assert_eq!(lines(&["\"x\\y"]), b"\"\\\"x\\\\y\"\n");
    }

    #[test]
    fn writer_refuses_unstorable_paths_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let err = write_in(dir.path(), ["ok", ""]).unwrap_err();
        assert!(matches!(err, ListFileError::InvalidPath { index: 1, reason: "is empty" }), "{err}");
        let err = write_in(dir.path(), ["a\0b"]).unwrap_err();
        assert!(matches!(err, ListFileError::InvalidPath { index: 0, .. }));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn many_long_paths() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> =
            (0..20_000).map(|i| PathBuf::from(format!("/data/{i:06}/{}", "ü".repeat(95)))).collect();
        let file = write_in(dir.path(), &paths).unwrap();
        assert_eq!(read(&file).unwrap().paths, paths);
    }

    #[test]
    fn parser_rules() {
        let input = b"\xEF\xBB\xBFfirst\r\n\n   \n\t\nsecond\nthird-no-newline";
        let contents = parse(input).unwrap();
        assert_eq!(
            contents.paths,
            vec![PathBuf::from("first"), PathBuf::from("second"), PathBuf::from("third-no-newline")]
        );
        assert!(contents.rejected.is_empty());
        assert_eq!(parse(b"").unwrap(), ListContents::default());
        assert_eq!(parse(b"\n\n").unwrap(), ListContents::default());
    }

    #[test]
    fn bad_lines_are_reported_with_line_numbers() {
        let input = b"good\nbad\0nul\n\"unterminated\n\"bad \\q escape\"\n\"a\"b\"\n\"\\400\"\n\"\"\n\"ok \\101\\n\"\nalso good\n";
        let contents = parse(input).unwrap();
        assert_eq!(contents.paths, vec![PathBuf::from("good"), PathBuf::from("ok A\n"), PathBuf::from("also good")]);
        let rejected: Vec<(usize, RejectReason)> = contents.rejected.iter().map(|r| (r.line, r.reason)).collect();
        assert_eq!(
            rejected,
            vec![
                (2, RejectReason::Nul),
                (3, RejectReason::BadQuoting("missing closing quote")),
                (4, RejectReason::BadQuoting("unknown escape")),
                (5, RejectReason::BadQuoting("unescaped quote inside the path")),
                (6, RejectReason::BadQuoting("unknown escape")),
                (7, RejectReason::BadQuoting("empty path")),
            ]
        );
        assert_eq!(contents.rejected[0].to_string(), "line 2: contains a NUL character");
        let nul_escape = parse(b"\"a\\000b\"\n").unwrap();
        assert_eq!(nul_escape.rejected[0].reason, RejectReason::Nul);
        assert_eq!(parse(b"\"\n").unwrap().rejected[0].reason, RejectReason::BadQuoting("missing closing quote"));
        assert_eq!(parse(b"\"ab\\\"\n").unwrap().rejected[0].reason, RejectReason::BadQuoting("missing closing quote"));
        assert_eq!(
            parse(b"\"ab\\1\"\n").unwrap().rejected[0].reason,
            RejectReason::BadQuoting("truncated octal escape")
        );
        assert_eq!(
            parse(b"\"ab\\18x\"\n").unwrap().rejected[0].reason,
            RejectReason::BadQuoting("invalid octal escape")
        );
    }

    #[test]
    fn utf16_lists_are_decoded() {
        let text = "C:\\Zoë\\a.png\r\nb 😀.jpg\r\n";
        let mut le = vec![0xFF, 0xFE];
        let mut be = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            le.extend_from_slice(&unit.to_le_bytes());
            be.extend_from_slice(&unit.to_be_bytes());
        }
        let expected = vec![PathBuf::from("C:\\Zoë\\a.png"), PathBuf::from("b 😀.jpg")];
        assert_eq!(parse(&le).unwrap().paths, expected);
        assert_eq!(parse(&be).unwrap().paths, expected);
        le.push(0);
        assert!(matches!(parse(&le), Err(ListFileError::Malformed(_))));
    }

    #[cfg(windows)]
    #[test]
    fn windows_rules() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let contents = parse(b"\\\\?\\C:\\long\\form.png\n\\\\?\\C:\\keep\\..\\verbatim\nlatin1 caf\xe9\n").unwrap();
        assert_eq!(contents.paths, vec![PathBuf::from(r"C:\long\form.png"), PathBuf::from(r"\\?\C:\keep\..\verbatim")]);
        assert_eq!(contents.rejected, vec![RejectedLine { line: 3, reason: RejectReason::InvalidUtf8 }]);
        // Unpaired surrogates survive a write/read cycle via a quoted WTF-8 line.
        let odd = PathBuf::from(OsString::from_wide(&[b'x' as u16, 0xD800, b'y' as u16]));
        let dir = tempfile::tempdir().unwrap();
        let file = write_in(dir.path(), [&odd]).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"\"x\\355\\240\\200y\"\n");
        assert_eq!(read(&file).unwrap().paths, vec![odd]);
    }

    #[cfg(unix)]
    #[test]
    fn unix_rules() {
        use std::os::unix::ffi::OsStrExt;
        let contents = parse(b"\\\\?\\C:\\x\nraw caf\xe9\n").unwrap();
        assert_eq!(contents.paths[0], PathBuf::from(r"\\?\C:\x"));
        assert_eq!(contents.paths[1].as_os_str().as_bytes(), b"raw caf\xe9");
        let odd = PathBuf::from(OsStr::from_bytes(b"/tmp/\xff\xfe name"));
        let dir = tempfile::tempdir().unwrap();
        let file = write_in(dir.path(), [&odd]).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"\"/tmp/\\377\\376 name\"\n");
        assert_eq!(read(&file).unwrap().paths, vec![odd]);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn size_limit_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.list");
        fs::write(&file, vec![b'a'; 2048]).unwrap();
        assert!(matches!(read_with_limit(&file, 1024), Err(ListFileError::TooLarge { len: 2048, max: 1024, .. })));
        assert_eq!(read_with_limit(&file, 4096).unwrap().paths.len(), 1);
        let missing = read(&dir.path().join("missing.list")).unwrap_err();
        assert!(matches!(missing, ListFileError::Io { .. }));
        assert!(missing.to_string().contains("missing.list"));
    }

    #[test]
    fn garbage_never_panics() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        for len in 0..300 {
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    [b'"', b'\\', b'\n', b'\r', b'0', b'7', b'a', 0, 0xFF, 0xFE, 0xEF, 0xBB, 0xBF]
                        [(state % 13) as usize]
                })
                .collect();
            let _ = parse(&bytes);
        }
    }

    #[test]
    fn only_batch_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mine = dir.path().join("my-own.list");
        fs::write(&mine, "x\n").unwrap();
        assert!(!remove_batch_file(&mine).unwrap());
        assert!(mine.exists());
        let lookalike = dir.path().join("lighter-batch-not-a-uuid.list");
        fs::write(&lookalike, "x\n").unwrap();
        assert!(!remove_batch_file(&lookalike).unwrap());
        assert!(lookalike.exists());
    }

    #[test]
    fn stale_batch_files_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let batch = write_in(dir.path(), ["a"]).unwrap();
        let partial = dir.path().join(format!("{BATCH_PREFIX}{}{PARTIAL_SUFFIX}", rand::uuid_v4()));
        fs::write(&partial, "a").unwrap();
        let other = dir.path().join("lighter-batch-other.list");
        fs::write(&other, "a").unwrap();
        assert_eq!(sweep_stale_in(dir.path(), Duration::from_secs(3600)).unwrap(), 0);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(sweep_stale_in(dir.path(), Duration::from_millis(1)).unwrap(), 2);
        assert!(!batch.exists() && !partial.exists() && other.exists());
    }
}
