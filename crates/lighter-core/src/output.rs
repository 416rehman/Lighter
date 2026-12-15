//! Output naming and crash-safe writes.
//!
//! Nothing is ever truncated in place: output goes to a sibling `.lighter.<uuid>.tmp`, is
//! flushed to disk, then renamed over (or next to) its final name in one step, and on Unix
//! the directory entry is flushed too. A crash at any point leaves either the old state or the
//! new one, plus at worst a stray temp file that discovery ignores and cleans up later.
//!
//! Names: `photo.png` → `photo.lighter.png`; taken → `photo.lighter (2).png`, `(3)`, …; a format change
//! keeps the stem (`photo.lighter.webp`, or `photo.webp` when overwriting). A compression suffix after
//! a short inner extension is one extension, as in browsers' download naming: `logs.tar.gz` →
//! `logs.lighter.tar.gz`, converted to Zstandard `logs.lighter.tar.zst`; see [`split_name`].

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use lighter_plugin_sdk::common::OutputMode;

/// Default filename suffix appended beside originals (`photo.png` -> `photo.lighter.png`).
pub const DEFAULT_SUFFIX: &str = ".lighter";
/// Prefix of our temp files.
pub const TEMP_PREFIX: &str = ".lighter.";
/// Suffix of our temp files.
pub const TEMP_SUFFIX: &str = ".tmp";
/// Collision suffixes tried before giving up (`name.lighter (2).ext` … `name.lighter (9999).ext`).
pub const MAX_COLLISION_INDEX: u32 = 9999;

/// True for `.lighter.<uuid>.tmp` names written by [`TempFile`].
pub fn is_temp_name(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(TEMP_PREFIX.as_bytes()) else { return false };
    let Some(id) = rest.strip_suffix(TEMP_SUFFIX.as_bytes()) else { return false };
    id.len() == 36
        && id
            .iter()
            .enumerate()
            .all(|(i, &b)| matches!(i, 8 | 13 | 18 | 23) == (b == b'-') && (b == b'-' || b.is_ascii_hexdigit()))
}

/// Compression formats that wrap another file. After a short inner extension they form one
/// extension with it (`.tar.gz`, `.sql.xz`, `.json.zst`).
const COMPRESSION_SUFFIXES: &[&str] = &["br", "bz", "bz2", "gz", "lz", "lz4", "lzma", "lzo", "xz", "z", "zst"];
/// Longest inner extension joined with a compression suffix (`tar`, `json`; not `backup`).
const MAX_INNER_EXTENSION: usize = 4;

fn is_compression_suffix(ext: &[u8]) -> bool {
    COMPRESSION_SUFFIXES.iter().any(|s| s.as_bytes().eq_ignore_ascii_case(ext))
}

/// Index of the `.` that starts the extension of `name` (see [`split_name`]).
fn extension_dot(name: &[u8]) -> Option<usize> {
    let last = name.iter().rposition(|&b| b == b'.').filter(|&i| i > 0)?;
    if !is_compression_suffix(&name[last + 1..]) {
        return Some(last);
    }
    let inner_dot = name[..last].iter().rposition(|&b| b == b'.').filter(|&i| i > 0);
    let compound = inner_dot.filter(|&i| {
        let inner = &name[i + 1..last];
        (1..=MAX_INNER_EXTENSION).contains(&inner.len())
            && inner.iter().all(u8::is_ascii_alphanumeric)
            && inner.iter().any(u8::is_ascii_alphabetic)
            // `x.min.gz` is our output of `x.gz`, not a `min.gz` file.
            && !inner.eq_ignore_ascii_case(b"min")
    });
    Some(compound.unwrap_or(last))
}

/// Splits a file name into stem and extension like `Path::file_stem` and `Path::extension`,
/// except that a compression suffix after a short inner extension (1-4 ASCII letters and digits,
/// at least one letter) belongs to the extension: `logs.tar.gz` → (`logs`, `tar.gz`),
/// `dump.sql.XZ` → (`dump`, `sql.XZ`), but `notes.gz` → (`notes`, `gz`) and
/// `backup.2024.gz` → (`backup.2024`, `gz`). Names starting with a dot and without another one
/// have no extension.
pub fn split_name(name: &OsStr) -> (&OsStr, Option<&OsStr>) {
    let bytes = name.as_encoded_bytes();
    match extension_dot(bytes) {
        // SAFETY: both halves are split immediately before or after an ASCII `.` of the encoded
        // bytes, which `OsStr::from_encoded_bytes_unchecked` documents as a valid boundary.
        Some(dot) => unsafe {
            (
                OsStr::from_encoded_bytes_unchecked(&bytes[..dot]),
                Some(OsStr::from_encoded_bytes_unchecked(&bytes[dot + 1..])),
            )
        },
        None => (name, None),
    }
}

/// The lowercase extension of a file name as [`split_name`] finds it; empty when it has none.
pub fn extension_lowercase(name: &OsStr) -> String {
    split_name(name).1.map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// True when a codec's output extension `out_ext` means another format than the input's
/// extension `in_ext` (whole, as [`split_name`] finds it; any case). An empty `out_ext`, the
/// whole input extension or its last part (`gz` for `tar.gz`) all mean the format was kept.
pub fn format_changed(in_ext: &str, out_ext: &str) -> bool {
    let last = in_ext.rsplit('.').next().unwrap_or(in_ext);
    !out_ext.is_empty() && !out_ext.eq_ignore_ascii_case(in_ext) && !out_ext.eq_ignore_ascii_case(last)
}

/// The extension an output gets from the input's (`in_ext`, as spelled on disk) and the codec's
/// (`out_ext`, lowercase):
/// - the format did not change ([`format_changed`]): the input's, as spelled;
/// - the codec gave a compression suffix for an input whose extension ends in another one:
///   only that suffix is replaced (`tar.gz` + `zst` → `tar.zst`);
/// - otherwise the codec's whole extension (`png` + `webp` → `webp`, `tgz` + `tar.zst` →
///   `tar.zst`).
pub fn output_extension(in_ext: Option<&OsStr>, out_ext: &str) -> Option<OsString> {
    let in_lower = in_ext.map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if !format_changed(&in_lower, out_ext) {
        return in_ext.map(OsStr::to_os_string);
    }
    if let Some((inner, suffix)) = in_lower.rsplit_once('.')
        && is_compression_suffix(suffix.as_bytes())
        && is_compression_suffix(out_ext.as_bytes())
    {
        return Some(OsString::from(format!("{inner}.{out_ext}")));
    }
    Some(OsString::from(out_ext))
}

fn has_stem_suffix(stem: &[u8], suffix: &[u8]) -> bool {
    if stem.ends_with(suffix) && stem.len() > suffix.len() {
        return true;
    }
    if let Some(open) = stem.iter().rposition(|&b| b == b'(')
        && stem.last() == Some(&b')')
        && open > suffix.len() + 1
        && stem[open - 1] == b' '
        && &stem[open - 1 - suffix.len()..open - 1] == suffix
    {
        let digits = &stem[open + 1..stem.len() - 1];
        return !digits.is_empty() && digits.iter().all(u8::is_ascii_digit);
    }
    false
}

/// `x.lighter` / `x.lighter (12)` (or legacy `x.min` / `x.min (12)`): the stem of a name Lighter wrote beside an original.
fn is_default_stem(stem: &[u8]) -> bool {
    has_stem_suffix(stem, DEFAULT_SUFFIX.as_bytes()) || has_stem_suffix(stem, b".min")
}

/// The lowercase extension of a name Lighter wrote: like [`extension_lowercase`], except that
/// the output of a file without an extension (`Makefile.lighter`, `Makefile.lighter (2)`) has none.
pub fn written_extension(name: &OsStr) -> String {
    if is_default_stem(name.as_encoded_bytes()) { String::new() } else { extension_lowercase(name) }
}

/// True for names Lighter writes beside originals by default (`x.lighter.ext`, `x.lighter (N).ext`,
/// `logs.lighter.tar.gz`, extensionless `Makefile.lighter`) and legacy `*.min` names.
pub fn is_output_name(name: &[u8]) -> bool {
    if is_default_stem(name) {
        return true;
    }
    let last = name.iter().rposition(|&b| b == b'.').filter(|&i| i > 0);
    // The plain last-dot split also recognises names written before compound extensions were
    // kept together (`logs.tar.min.gz`).
    [last, extension_dot(name)].into_iter().flatten().any(|i| is_default_stem(&name[..i]))
}

/// `is_output_name` expanded for custom [`OutputSettings::suffix`] templates (e.g. `small_{name}`, `{name}_opt`, `{name}-{date}`).
pub fn is_output_name_with_pattern(name: &[u8], pattern: &str) -> bool {
    if is_output_name(name) {
        return true;
    }
    let last = name.iter().rposition(|&b| b == b'.').filter(|&i| i > 0);
    if last.is_none() {
        return matches_pattern_stem(name, pattern);
    }
    [last, extension_dot(name)].into_iter().flatten().any(|i| matches_pattern_stem(&name[..i], pattern))
}

/// Reuse a saved name when editing a result so a chain gets a single suffix
/// and a fresh collision number, e.g. photo.lighter (2).jpg.
pub(crate) fn chained_stem<'a>(stem: &'a OsStr, pattern: &str) -> Option<&'a OsStr> {
    let text = stem.to_str()?;
    let matches = if pattern == DEFAULT_SUFFIX {
        has_stem_suffix(text.as_bytes(), DEFAULT_SUFFIX.as_bytes())
    } else {
        matches_pattern_stem(text.as_bytes(), pattern)
    };
    if !matches {
        return None;
    }
    let base = strip_collision_suffix(text.as_bytes());
    Some(OsStr::new(&text[..base.len()]))
}

fn strip_collision_suffix(stem: &[u8]) -> &[u8] {
    if let Some(open) = stem.iter().rposition(|&b| b == b'(')
        && stem.last() == Some(&b')')
        && open >= 2
        && stem[open - 1] == b' '
    {
        let digits = &stem[open + 1..stem.len() - 1];
        if !digits.is_empty() && digits.iter().all(u8::is_ascii_digit) {
            return &stem[..open - 1];
        }
    }
    stem
}

fn is_ymd_date(b: &[u8]) -> bool {
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn match_prefix_with_date(mut bytes: &[u8], pat: &str) -> Option<usize> {
    let mut matched = 0usize;
    let mut parts = pat.split("{date}").peekable();
    while let Some(lit) = parts.next() {
        let lit_b = lit.as_bytes();
        if !bytes.starts_with(lit_b) {
            return None;
        }
        bytes = &bytes[lit_b.len()..];
        matched += lit_b.len();
        if parts.peek().is_some() {
            if bytes.len() < 10 || !is_ymd_date(&bytes[..10]) {
                return None;
            }
            bytes = &bytes[10..];
            matched += 10;
        }
    }
    Some(matched)
}

fn match_suffix_with_date(mut bytes: &[u8], pat: &str) -> Option<usize> {
    let mut matched = 0usize;
    let mut parts = pat.rsplit("{date}").peekable();
    while let Some(lit) = parts.next() {
        let lit_b = lit.as_bytes();
        if !bytes.ends_with(lit_b) {
            return None;
        }
        bytes = &bytes[..bytes.len() - lit_b.len()];
        matched += lit_b.len();
        if parts.peek().is_some() {
            if bytes.len() < 10 || !is_ymd_date(&bytes[bytes.len() - 10..]) {
                return None;
            }
            bytes = &bytes[..bytes.len() - 10];
            matched += 10;
        }
    }
    Some(matched)
}

fn matches_pattern_stem(stem: &[u8], pattern: &str) -> bool {
    let display: Cow<'_, str> =
        if pattern.contains("{name}") { Cow::Borrowed(pattern) } else { Cow::Owned(format!("{{name}}{pattern}")) };
    if display.is_empty() || display.as_ref() == "{name}" {
        return false;
    }
    let base = strip_collision_suffix(stem);
    let Some((prefix, suffix)) = display.split_once("{name}") else {
        return false;
    };
    if prefix.is_empty() && suffix.is_empty() || suffix.contains("{name}") {
        return false;
    }
    let Some(pre_len) = match_prefix_with_date(base, prefix) else {
        return false;
    };
    let rest = &base[pre_len..];
    let Some(suf_len) = match_suffix_with_date(rest, suffix) else {
        return false;
    };
    rest.len() > suf_len
}

fn utc_ymd_now() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}

/// The `n`-th candidate file name (1-based) for an output.
pub fn candidate_name(stem: &OsStr, ext: Option<&OsStr>, mode: OutputMode, n: u32) -> OsString {
    candidate_name_with_suffix(stem, ext, mode, DEFAULT_SUFFIX, n)
}

/// The `n`-th candidate file name (1-based) for an output using a custom `suffix`/template in Beside mode.
pub fn candidate_name_with_suffix(
    stem: &OsStr,
    ext: Option<&OsStr>,
    mode: OutputMode,
    suffix: &str,
    n: u32,
) -> OsString {
    let date = if mode == OutputMode::Beside && suffix.contains("{date}") { utc_ymd_now() } else { String::new() };
    candidate_name_with_date(stem, ext, mode, suffix, n, &date)
}

fn candidate_name_with_date(
    stem: &OsStr,
    ext: Option<&OsStr>,
    mode: OutputMode,
    pattern: &str,
    n: u32,
    date: &str,
) -> OsString {
    let mut out = if mode == OutputMode::Beside {
        let expanded: Cow<'_, str> = if pattern.contains("{date}") {
            Cow::Owned(pattern.replace("{date}", date))
        } else {
            Cow::Borrowed(pattern)
        };
        if expanded.contains("{name}") {
            let mut built = OsString::new();
            let mut parts = expanded.split("{name}").peekable();
            while let Some(part) = parts.next() {
                built.push(part);
                if parts.peek().is_some() {
                    built.push(stem);
                }
            }
            built
        } else {
            let mut built = OsString::from(stem);
            built.push(expanded.as_ref());
            built
        }
    } else {
        OsString::from(stem)
    };
    if n >= 2 {
        out.push(format!(" ({n})"));
    }
    if let Some(ext) = ext {
        out.push(".");
        out.push(ext);
    }
    out
}

/// Writes a small file atomically (config, journal snapshots): temp + fsync + rename, replacing
/// any existing file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut tmp = TempFile::create_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.finish()?;
    tmp.persist(path, true).map_err(|e| e.error)
}

/// A sibling temp file that is removed unless it is persisted.
#[derive(Debug)]
pub struct TempFile {
    path: PathBuf,
    file: Option<File>,
    persisted: bool,
}

/// [`TempFile::persist`] failed; the temp file is handed back unchanged (dropping it deletes it).
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct PersistError {
    pub error: io::Error,
    pub temp: TempFile,
}

fn temp_name() -> String {
    format!("{TEMP_PREFIX}{}{TEMP_SUFFIX}", uuid::Uuid::new_v4())
}

impl TempFile {
    /// Creates `<dir>/.lighter.<uuid>.tmp` (never an existing file).
    pub fn create_in(dir: &Path) -> io::Result<TempFile> {
        let path = dir.join(temp_name());
        let file = OpenOptions::new().write(true).create_new(true).open(&path)?;
        Ok(TempFile { path, file: Some(file), persisted: false })
    }

    /// Moves a finished file (a codec's scratch output) to `<dir>/.lighter.<uuid>.tmp`, copying
    /// when it lives on another volume.
    pub fn adopt(src: &Path, dir: &Path) -> io::Result<TempFile> {
        let path = dir.join(temp_name());
        match fs::rename(src, &path) {
            Ok(()) => {}
            Err(_) => {
                let mut tmp = TempFile::create_in(dir)?;
                let mut reader = File::open(src)?;
                io::copy(&mut reader, tmp.file.as_mut().expect("open temp"))?;
                drop(reader);
                let _ = fs::remove_file(src);
                return Ok(tmp);
            }
        }
        let file = OpenOptions::new().write(true).open(&path)?;
        Ok(TempFile { path, file: Some(file), persisted: false })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.as_mut().ok_or_else(closed)?.write_all(bytes)
    }

    /// Copies timestamps (and on Unix the permission bits) from `original`.
    pub fn copy_metadata_from(&mut self, original: &fs::Metadata) -> io::Result<()> {
        let file = self.file.as_ref().ok_or_else(closed)?;
        let mut times = fs::FileTimes::new();
        if let Ok(m) = original.modified() {
            times = times.set_modified(m);
        }
        if let Ok(a) = original.accessed() {
            times = times.set_accessed(a);
        }
        #[cfg(windows)]
        if let Ok(c) = original.created() {
            use std::os::windows::fs::FileTimesExt;
            times = times.set_created(c);
        }
        file.set_times(times)?;
        #[cfg(unix)]
        {
            self.copy_permissions_from(original)?;
        }
        Ok(())
    }

    /// Copies only permission bits on Unix without overriding the output file's timestamps.
    pub fn copy_permissions_from(&mut self, original: &fs::Metadata) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = self.file.as_ref().ok_or_else(closed)?;
            let mode = original.permissions().mode() & 0o7777;
            file.set_permissions(fs::Permissions::from_mode(mode | 0o200))?;
        }
        #[cfg(not(unix))]
        let _ = original;
        Ok(())
    }

    /// Flushes data and metadata to stable storage and closes the handle.
    pub fn finish(&mut self) -> io::Result<()> {
        let file = self.file.take().ok_or_else(closed)?;
        file.sync_all()
    }

    /// Size written so far.
    pub fn len(&self) -> io::Result<u64> {
        fs::metadata(&self.path).map(|m| m.len())
    }

    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Renames onto `target`. With `replace = false` an existing `target` fails with
    /// `AlreadyExists` and nothing changes.
    pub fn persist(mut self, target: &Path, replace: bool) -> Result<(), PersistError> {
        self.file.take();
        let result = if replace { rename_replace(&self.path, target) } else { rename_noreplace(&self.path, target) };
        match result {
            Ok(()) => {
                self.persisted = true;
                if let Some(dir) = target.parent() {
                    let _ = sync_dir(dir);
                }
                Ok(())
            }
            Err(error) => Err(PersistError { error, temp: self }),
        }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.persisted {
            self.file.take();
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn closed() -> io::Error {
    io::Error::other("temp file already closed")
}

/// Flushes a directory entry change to disk (Unix); a no-op on Windows, where
/// `MOVEFILE_WRITE_THROUGH` already covers it.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Atomic rename that replaces `to` if it exists.
pub fn rename_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        win::move_file(from, to, true)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

/// Atomic rename that fails with `AlreadyExists` instead of replacing `to`.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        win::move_file(from, to, false)
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        unix::rename_noreplace_linux(from, to)
    }
    #[cfg(target_os = "macos")]
    {
        unix::rename_noreplace_macos(from, to)
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android", target_os = "macos"))))]
    {
        unix::rename_noreplace_link(from, to)
    }
}

#[cfg(windows)]
mod win {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};

    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let abs = std::path::absolute(path)?;
        let v = crate::paths::verbatim(&abs);
        Ok(v.as_os_str().encode_wide().chain(std::iter::once(0)).collect())
    }

    pub(super) fn move_file(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
        let from_w = wide(from)?;
        let to_w = wide(to)?;
        let flags = MOVEFILE_WRITE_THROUGH | if replace { MOVEFILE_REPLACE_EXISTING } else { 0 };
        // SAFETY: both buffers are NUL-terminated UTF-16 strings that outlive the call.
        let ok = unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), flags) };
        if ok != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn c(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
    }

    /// Hard link then unlink: atomic no-clobber on file systems without a native flag.
    pub(super) fn rename_noreplace_link(from: &Path, to: &Path) -> io::Result<()> {
        match std::fs::hard_link(from, to) {
            Ok(()) => std::fs::remove_file(from),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
            Err(_) => {
                // No hard links (FAT, some network file systems): check, then rename.
                if std::fs::symlink_metadata(to).is_ok() {
                    return Err(io::Error::from(io::ErrorKind::AlreadyExists));
                }
                std::fs::rename(from, to)
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn rename_noreplace_linux(from: &Path, to: &Path) -> io::Result<()> {
        let (f, t) = (c(from)?, c(to)?);
        // SAFETY: valid NUL-terminated paths; AT_FDCWD resolves them like rename(2).
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                f.as_ptr(),
                libc::AT_FDCWD,
                t.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => rename_noreplace_link(from, to),
            _ => Err(err),
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn rename_noreplace_macos(from: &Path, to: &Path) -> io::Result<()> {
        let (f, t) = (c(from)?, c(to)?);
        // SAFETY: valid NUL-terminated paths.
        let rc = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOTSUP) | Some(libc::EINVAL) => rename_noreplace_link(from, to),
            _ => Err(err),
        }
    }
}

/// Clears the read-only attribute so our own earlier output can be replaced.
pub fn make_writable(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let mut perm = meta.permissions();
    if perm.readonly() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perm.set_mode(perm.mode() | 0o200);
        }
        #[cfg(not(unix))]
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        fs::set_permissions(path, perm)?;
    }
    Ok(())
}

/// Move an in-place result aside before restoring the original. Never adopt a user's file as
/// a temporary file: dropping a temp on an error would delete it.
pub(crate) fn keep_as_copy(path: &Path, taken: &dyn Fn(&Path) -> bool) -> io::Result<PathBuf> {
    let (stem, ext) = split_name(path.file_name().unwrap_or_default());
    for n in 1..=MAX_COLLISION_INDEX {
        let copy = path.with_file_name(candidate_name(stem, ext, OutputMode::Beside, n));
        if taken(&copy) {
            continue;
        }
        match rename_noreplace(path, &copy) {
            Ok(()) => return Ok(copy),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free name for the previous result"))
}

/// Picks a free name in `dir` and publishes `temp` there without ever replacing an existing
/// file. Returns the final path. `taken` names paths that are free on disk only for a moment (an
/// original between its move to the trash and its replacement) and must not be used either.
pub fn publish_noclobber(
    temp: TempFile,
    dir: &Path,
    stem: &OsStr,
    ext: Option<&OsStr>,
    mode: OutputMode,
    taken: &dyn Fn(&Path) -> bool,
) -> io::Result<PathBuf> {
    publish_noclobber_with_suffix(temp, dir, stem, ext, mode, DEFAULT_SUFFIX, taken)
}

/// Like [`publish_noclobber`], but uses a custom filename `suffix` in Beside mode.
pub fn publish_noclobber_with_suffix(
    mut temp: TempFile,
    dir: &Path,
    stem: &OsStr,
    ext: Option<&OsStr>,
    mode: OutputMode,
    suffix: &str,
    taken: &dyn Fn(&Path) -> bool,
) -> io::Result<PathBuf> {
    for n in 1..=MAX_COLLISION_INDEX {
        let target = dir.join(candidate_name_with_suffix(stem, ext, mode, suffix, n));
        // On disk first: a name is reserved before its file goes, and released after it is back.
        if fs::symlink_metadata(&target).is_ok() || taken(&target) {
            continue;
        }
        match temp.persist(&target, false) {
            Ok(()) => return Ok(target),
            // Someone took the name between the check and the rename.
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => temp = e.temp,
            Err(e) => return Err(e.error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{MAX_COLLISION_INDEX} output names for {} are already taken", stem.to_string_lossy()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let s = OsStr::new("photo");
        let png = Some(OsStr::new("png"));
        assert_eq!(candidate_name(s, png, OutputMode::Beside, 1), "photo.lighter.png");
        assert_eq!(candidate_name(s, png, OutputMode::Beside, 2), "photo.lighter (2).png");
        assert_eq!(candidate_name_with_suffix(s, png, OutputMode::Beside, "_small", 1), "photo_small.png");
        assert_eq!(candidate_name_with_suffix(s, png, OutputMode::Beside, "", 1), "photo.png");
        assert_eq!(candidate_name_with_suffix(s, png, OutputMode::Beside, "", 2), "photo (2).png");
        assert_eq!(
            candidate_name_with_date(s, png, OutputMode::Beside, "small_{name}", 1, "2026-12-13"),
            "small_photo.png"
        );
        assert_eq!(
            candidate_name_with_date(s, png, OutputMode::Beside, "{name}-{date}", 2, "2026-12-13"),
            "photo-2026-12-13 (2).png"
        );
        assert_eq!(candidate_name_with_date(s, png, OutputMode::Beside, "{name}", 2, "2026-12-13"), "photo (2).png");
        assert_eq!(candidate_name(s, png, OutputMode::Overwrite, 1), "photo.png");
        assert_eq!(candidate_name(s, png, OutputMode::Overwrite, 3), "photo (3).png");
        assert_eq!(candidate_name(s, None, OutputMode::Beside, 1), "photo.lighter");
        let ext = |input: Option<&str>, out: &str| output_extension(input.map(OsStr::new), out);
        assert_eq!(ext(Some("PNG"), "png").unwrap(), "PNG");
        assert_eq!(ext(Some("PNG"), "webp").unwrap(), "webp");
        assert_eq!(ext(None, "webp").unwrap(), "webp");
        assert_eq!(ext(Some("bin"), "").unwrap(), "bin");
        assert_eq!(ext(None, ""), None);
    }

    #[test]
    fn compound_extensions_stay_together() {
        let split = |name: &str| {
            let (stem, ext) = split_name(OsStr::new(name));
            (stem.to_str().unwrap().to_owned(), ext.map(|e| e.to_str().unwrap().to_owned()))
        };
        let parts = |stem: &str, ext: Option<&str>| (stem.to_owned(), ext.map(str::to_owned));
        assert_eq!(split("logs.tar.gz"), parts("logs", Some("tar.gz")));
        assert_eq!(split("Logs.TAR.GZ"), parts("Logs", Some("TAR.GZ")));
        assert_eq!(split("dump.sql.xz"), parts("dump", Some("sql.xz")));
        assert_eq!(split("data.json.zst"), parts("data", Some("json.zst")));
        assert_eq!(split("a.b.tar.bz2"), parts("a.b", Some("tar.bz2")));
        assert_eq!(split("notes.gz"), parts("notes", Some("gz")));
        assert_eq!(split("logs.tgz"), parts("logs", Some("tgz")));
        assert_eq!(split("backup.2024.gz"), parts("backup.2024", Some("gz")), "a version is not an extension");
        assert_eq!(split("site.backup.gz"), parts("site.backup", Some("gz")), "inner part too long");
        assert_eq!(split("x.lighter.gz"), parts("x.lighter", Some("gz")), "our output of x.gz");
        assert_eq!(split("x.min.gz"), parts("x.min", Some("gz")), "legacy output of x.gz");
        assert_eq!(split("photo.png"), parts("photo", Some("png")));
        assert_eq!(split(".tar.gz"), parts(".tar", Some("gz")), "a dot file's stem keeps its dot");
        assert_eq!(split(".bashrc"), parts(".bashrc", None));
        assert_eq!(split("Makefile"), parts("Makefile", None));
        assert_eq!(split("archive.tar"), parts("archive", Some("tar")));
        assert_eq!(extension_lowercase(OsStr::new("Logs.TAR.GZ")), "tar.gz");
        assert_eq!(written_extension(OsStr::new("logs.lighter (2).tar.zst")), "tar.zst");
        assert_eq!(written_extension(OsStr::new("Makefile.lighter")), "");
        assert_eq!(written_extension(OsStr::new("Makefile.lighter (3)")), "");
        assert_eq!(written_extension(OsStr::new("Makefile.min")), "");
        assert_eq!(written_extension(OsStr::new("Makefile.min (3)")), "");
        assert_eq!(written_extension(OsStr::new("photo.PNG")), "png");

        assert!(!format_changed("tar.gz", "gz") && !format_changed("tar.gz", "TAR.GZ") && !format_changed("png", ""));
        assert!(format_changed("tar.gz", "zst") && format_changed("tgz", "tar.zst") && format_changed("png", "webp"));

        let ext = |input: &str, out: &str| output_extension(Some(OsStr::new(input)), out).unwrap();
        assert_eq!(ext("TAR.GZ", "gz"), "TAR.GZ", "kept format keeps its spelling");
        assert_eq!(ext("tar.gz", "zst"), "tar.zst", "a new suffix replaces only the old one");
        assert_eq!(ext("tar.gz", "tar.zst"), "tar.zst");
        assert_eq!(ext("tgz", "tar.zst"), "tar.zst");
        assert_eq!(ext("tar", "tar.zst"), "tar.zst");
        assert_eq!(ext("gz", "zst"), "zst");
        assert_eq!(ext("svg.gz", "svgz"), "svgz");

        let s = OsStr::new("logs");
        let tgz = Some(OsStr::new("tar.zst"));
        assert_eq!(candidate_name(s, tgz, OutputMode::Beside, 1), "logs.lighter.tar.zst");
        assert_eq!(candidate_name(s, tgz, OutputMode::Beside, 2), "logs.lighter (2).tar.zst");
        assert_eq!(candidate_name(s, tgz, OutputMode::Overwrite, 1), "logs.tar.zst");
    }

    #[test]
    fn recognises_our_own_files() {
        assert!(is_temp_name(b".lighter.0f8fad5b-d9cb-469f-a165-70867728950e.tmp"));
        assert!(!is_temp_name(b".lighter.notauuid.tmp"));
        assert!(!is_temp_name(b".lighter.0f8fad5b-d9cb-469f-a165-70867728950e.tmpx"));
        assert!(is_output_name(b"photo.lighter.png"));
        assert!(is_output_name(b"photo.lighter (12).png"));
        assert!(!is_output_name(b".lighter.png"));
        assert!(!is_output_name(b"photo.lighter (x).png"));
        assert!(!is_output_name(b"lighter.png"));
        assert!(is_output_name(b"Makefile.lighter"), "outputs of files without an extension");
        assert!(is_output_name(b"Makefile.lighter (3)"));
        assert!(!is_output_name(b".lighter"));
        assert!(!is_output_name(b".lighter (2)"));
        assert!(is_output_name(b"logs.lighter.tar.gz"));
        assert!(is_output_name(b"logs.lighter (2).tar.zst"));
        assert!(is_output_name(b"x.lighter.gz"));
        assert!(is_output_name(b"photo.min.png"));
        assert!(is_output_name(b"photo.min (12).png"));
        assert!(is_output_name(b"jquery.min.js"));
        assert!(!is_output_name(b"photo.png"));
        assert!(!is_output_name(b".min.png"));
        assert!(!is_output_name(b".min (2)"));
        assert!(!is_output_name(b"photo.min (x).png"));
        assert!(!is_output_name(b"min.png"));
        assert!(!is_output_name(b"photo (2).png"));
        assert!(is_output_name(b"Makefile.min"), "legacy outputs of files without an extension");
        assert!(is_output_name(b"Makefile.min (3)"));
        assert!(!is_output_name(b".min"));
        assert!(!is_output_name(b"Makefile"));
        assert!(!is_output_name(b"Makefile.min (x)"));
        assert!(is_output_name(b"logs.min.tar.gz"));
        assert!(is_output_name(b"logs.min (2).tar.zst"));
        assert!(is_output_name(b"logs.tar.min.gz"), "names from before compound extensions");
        assert!(is_output_name(b"x.min.gz"));
        assert!(!is_output_name(b"logs.tar.gz"));
        assert!(!is_output_name(b"min.tar.gz"));
        assert!(is_output_name_with_pattern(b"photo_tiny.png", "_tiny"));
        assert!(is_output_name_with_pattern(b"photo_tiny (2).png", "_tiny"));
        assert!(is_output_name_with_pattern(b"small_photo.png", "small_{name}"));
        assert!(is_output_name_with_pattern(b"photo-2026-12-13.png", "{name}-{date}"));
        assert!(!is_output_name_with_pattern(b"photo.png", ""));
        assert!(!is_output_name_with_pattern(b"photo.png", "{name}"));
        assert!(!is_output_name_with_pattern(b"small_.png", "small_{name}"));
    }

    #[test]
    fn collisions_never_clobber() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.lighter.png"), b"keep").unwrap();
        std::fs::write(dir.path().join("a.lighter (2).png"), b"keep2").unwrap();
        let mut t = TempFile::create_in(dir.path()).unwrap();
        t.write_all(b"new").unwrap();
        t.finish().unwrap();
        let out =
            publish_noclobber(t, dir.path(), OsStr::new("a"), Some(OsStr::new("png")), OutputMode::Beside, &|_| false)
                .unwrap();
        assert_eq!(out.file_name().unwrap(), "a.lighter (3).png");
        assert_eq!(std::fs::read(dir.path().join("a.lighter.png")).unwrap(), b"keep");
        assert_eq!(std::fs::read(dir.path().join("a.lighter (2).png")).unwrap(), b"keep2");
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3, "no temp left");

        std::fs::write(dir.path().join("logs.lighter.tar.zst"), b"keep").unwrap();
        let mut t = TempFile::create_in(dir.path()).unwrap();
        t.write_all(b"zst").unwrap();
        t.finish().unwrap();
        let (stem, in_ext) = split_name(OsStr::new("logs.tar.gz"));
        let ext = output_extension(in_ext, "zst");
        let out = publish_noclobber(t, dir.path(), stem, ext.as_deref(), OutputMode::Beside, &|_| false).unwrap();
        assert_eq!(out.file_name().unwrap(), "logs.lighter (2).tar.zst");
    }

    #[test]
    fn reserved_names_are_skipped_like_existing_ones() {
        let dir = tempfile::tempdir().unwrap();
        let reserved = dir.path().join("song.opus");
        let mut t = TempFile::create_in(dir.path()).unwrap();
        t.write_all(b"other").unwrap();
        t.finish().unwrap();
        let taken = |p: &Path| p == reserved;
        let out = publish_noclobber(
            t,
            dir.path(),
            OsStr::new("song"),
            Some(OsStr::new("opus")),
            OutputMode::Overwrite,
            &taken,
        )
        .unwrap();
        assert_eq!(out.file_name().unwrap(), "song (2).opus");
        assert!(!reserved.exists(), "the reserved name stays free for its own file");
    }

    #[test]
    fn noreplace_and_replace_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("t.bin");
        std::fs::write(&target, b"old").unwrap();
        let mut t = TempFile::create_in(dir.path()).unwrap();
        t.write_all(b"new").unwrap();
        t.finish().unwrap();
        let tmp = t.path().to_path_buf();
        let err = rename_noreplace(&tmp, &target).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(tmp.exists());
        t.persist(&target, true).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!tmp.exists());
    }

    #[test]
    fn dropped_temp_leaves_nothing_and_target_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("doc.pdf");
        std::fs::write(&target, b"original").unwrap();
        {
            let mut t = TempFile::create_in(dir.path()).unwrap();
            t.write_all(&vec![7u8; 1 << 20]).unwrap();
            // An error mid-write (simulated by dropping before persist) must not leave a partial file.
        }
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![OsString::from("doc.pdf")]);
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
    }

    #[test]
    fn write_atomic_replaces_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        write_atomic(&p, b"first version, long").unwrap();
        write_atomic(&p, b"second").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn metadata_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("o.png");
        std::fs::write(&orig, b"x").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        File::options().write(true).open(&orig).unwrap().set_modified(old).unwrap();
        let meta = std::fs::metadata(&orig).unwrap();
        let mut t = TempFile::create_in(dir.path()).unwrap();
        t.write_all(b"y").unwrap();
        t.copy_metadata_from(&meta).unwrap();
        t.finish().unwrap();
        let out = dir.path().join("o.lighter.png");
        t.persist(&out, false).unwrap();
        assert_eq!(std::fs::metadata(&out).unwrap().modified().unwrap(), old);
    }

    #[cfg(windows)]
    #[test]
    fn long_paths_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        for i in 0..8 {
            deep.push(format!("{i}_{}", "d".repeat(40)));
        }
        std::fs::create_dir_all(&deep).unwrap();
        assert!(deep.as_os_str().len() > 300);
        let mut t = TempFile::create_in(&deep).unwrap();
        t.write_all(b"z").unwrap();
        t.finish().unwrap();
        let out = publish_noclobber(t, &deep, OsStr::new("f"), Some(OsStr::new("txt")), OutputMode::Beside, &|_| false)
            .unwrap();
        assert_eq!(std::fs::read(out).unwrap(), b"z");
    }
}
