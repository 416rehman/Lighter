//! Reproducible archives: entries sorted by path, owned by root (0:0),
//! every timestamp `SOURCE_DATE_EPOCH`, permissions decided by the caller rather than by the
//! build machine's umask. The same inputs give byte-identical tar, .tar.xz and zip files on every
//! host.

use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Where an entry's bytes come from.
#[derive(Debug, Clone)]
pub enum Source {
    File(PathBuf),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone)]
pub enum Kind {
    File { source: Source, mode: u32 },
    Dir,
    Symlink { target: String },
}

/// One archive member, named by its `/`-separated path inside the archive.
#[derive(Debug, Clone)]
pub struct Entry {
    pub path: String,
    pub kind: Kind,
}

/// `rw-r--r--`
pub const MODE_FILE: u32 = 0o644;
/// `rwxr-xr-x`
pub const MODE_EXECUTABLE: u32 = 0o755;

impl Entry {
    pub fn file(path: impl Into<String>, source: impl Into<PathBuf>, mode: u32) -> Entry {
        Entry { path: path.into(), kind: Kind::File { source: Source::File(source.into()), mode } }
    }

    pub fn bytes(path: impl Into<String>, data: impl Into<Vec<u8>>, mode: u32) -> Entry {
        Entry { path: path.into(), kind: Kind::File { source: Source::Bytes(data.into()), mode } }
    }

    pub fn dir(path: impl Into<String>) -> Entry {
        Entry { path: path.into(), kind: Kind::Dir }
    }

    pub fn symlink(path: impl Into<String>, target: impl Into<String>) -> Entry {
        Entry { path: path.into(), kind: Kind::Symlink { target: target.into() } }
    }
}

/// Every folder, file and symbolic link below `dir`, named `<prefix>/<relative path>` (or the
/// relative path alone when `prefix` is empty). A file is executable (0755) when
/// `executable(relative path, path)` says so, and 0644 otherwise: modes come from what the
/// package needs, not from the file system it was staged on.
pub fn tree(dir: &Path, prefix: &str, executable: &dyn Fn(&str, &Path) -> bool) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    walk(dir, dir, prefix, executable, &mut out)?;
    Ok(out)
}

fn walk(
    root: &Path,
    dir: &Path,
    prefix: &str,
    executable: &dyn Fn(&str, &Path) -> bool,
    out: &mut Vec<Entry>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let relative = path
            .strip_prefix(root)?
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let name = if prefix.is_empty() { relative.clone() } else { format!("{prefix}/{relative}") };
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let target = std::fs::read_link(&path)?.to_string_lossy().replace('\\', "/");
            out.push(Entry::symlink(name, target));
        } else if kind.is_dir() {
            out.push(Entry::dir(name));
            walk(root, &path, prefix, executable, out)?;
        } else {
            let mode = if executable(&relative, &path) { MODE_EXECUTABLE } else { MODE_FILE };
            out.push(Entry::file(name, path, mode));
        }
    }
    Ok(())
}

/// Whether the file's owner may execute it (always false on Windows, which has no such bit).
#[cfg(unix)]
pub fn owner_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o100 != 0)
}

#[cfg(not(unix))]
pub fn owner_executable(_: &Path) -> bool {
    false
}

fn sorted(mut entries: Vec<Entry>) -> Result<Vec<Entry>> {
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    for pair in entries.windows(2) {
        if pair[0].path == pair[1].path {
            bail!("the archive would hold {} twice", pair[0].path);
        }
    }
    for entry in &entries {
        if entry.path.is_empty()
            || entry.path.starts_with('/')
            || entry.path.split('/').any(|p| p == ".." || p.is_empty())
        {
            bail!("{:?} is not a relative archive path", entry.path);
        }
    }
    Ok(entries)
}

fn open(source: &Source) -> Result<Box<dyn Read + '_>> {
    Ok(match source {
        Source::File(path) => {
            Box::new(std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?)
        }
        Source::Bytes(bytes) => Box::new(bytes.as_slice()),
    })
}

fn size(source: &Source) -> Result<u64> {
    Ok(match source {
        Source::File(path) => std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?.len(),
        Source::Bytes(bytes) => bytes.len() as u64,
    })
}

/// Writes a GNU tar of `entries` to `out` and returns it.
pub fn write_tar<W: Write>(out: W, entries: Vec<Entry>, mtime: u64) -> Result<W> {
    let mut builder = tar::Builder::new(out);
    for entry in sorted(entries)? {
        let mut header = tar::Header::new_gnu();
        header.set_mtime(mtime);
        header.set_uid(0);
        header.set_gid(0);
        header.set_username("root")?;
        header.set_groupname("root")?;
        match &entry.kind {
            Kind::File { source, mode } => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(*mode);
                header.set_size(size(source)?);
                builder
                    .append_data(&mut header, &entry.path, open(source)?)
                    .with_context(|| format!("adding {} to the tar", entry.path))?;
            }
            Kind::Dir => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(MODE_EXECUTABLE);
                header.set_size(0);
                builder.append_data(&mut header, format!("{}/", entry.path), std::io::empty())?;
            }
            Kind::Symlink { target } => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header.set_size(0);
                builder.append_link(&mut header, &entry.path, target)?;
            }
        }
    }
    builder.into_inner().context("finishing the tar")
}

/// An xz stream with liblzma's default preset (6), compressed in independent 24 MiB blocks on
/// up to eight threads. Block boundaries depend only on the input, so the output is the same
/// whatever the thread count. Call [`lzma_rust2::XzWriterMt::finish`] when done.
pub fn xz<W: Write>(out: W) -> Result<lzma_rust2::XzWriterMt<W>> {
    let mut options = lzma_rust2::XzOptions::with_preset(6);
    options.set_block_size(std::num::NonZeroU64::new(24 << 20));
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8) as u32;
    lzma_rust2::XzWriterMt::new(out, options, workers).context("starting the xz encoder")
}

/// Writes `<file>` as a `.tar.xz` of `entries`.
pub fn write_tar_xz(file: &Path, entries: Vec<Entry>, mtime: u64) -> Result<()> {
    let out = std::fs::File::create(file).with_context(|| format!("creating {}", file.display()))?;
    let encoder = xz(std::io::BufWriter::new(out))?;
    let encoder = write_tar(encoder, entries, mtime)?;
    let mut out = encoder.finish().with_context(|| format!("compressing {}", file.display()))?;
    out.flush()?;
    Ok(())
}

/// Writes a zip of `entries` to `out`: `stored` (the payloads are compressed already) or
/// deflated.
pub fn write_zip<W: Write + Seek>(out: W, entries: Vec<Entry>, mtime: u64, stored: bool) -> Result<W> {
    let (year, month, day, hour, minute, second) = civil(mtime.max(315_532_800));
    let time = zip::DateTime::from_date_and_time(year as u16, month, day, hour, minute, second)
        .map_err(|e| anyhow::anyhow!("SOURCE_DATE_EPOCH {mtime} cannot be a zip time: {e}"))?;
    let method = if stored { zip::CompressionMethod::Stored } else { zip::CompressionMethod::Deflated };
    let mut writer = zip::ZipWriter::new(out);
    for entry in sorted(entries)? {
        let options = zip::write::SimpleFileOptions::default()
            .last_modified_time(time)
            .compression_method(method)
            .system(zip::System::Unix);
        match &entry.kind {
            Kind::File { source, mode } => {
                let large = size(source)? >= u64::from(u32::MAX);
                writer.start_file(&entry.path, options.unix_permissions(*mode).large_file(large))?;
                std::io::copy(&mut open(source)?, &mut writer)
                    .with_context(|| format!("adding {} to the zip", entry.path))?;
            }
            Kind::Dir => writer.add_directory(format!("{}/", entry.path), options.unix_permissions(MODE_EXECUTABLE))?,
            Kind::Symlink { target } => writer.add_symlink(&entry.path, target, options)?,
        }
    }
    writer.finish().context("finishing the zip")
}

/// UTC civil time of a Unix timestamp: (year, month, day, hour, minute, second).
pub(crate) fn civil(secs: u64) -> (i64, u8, u8, u8, u8, u8) {
    let secs = secs as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month as u8, day as u8, (rem / 3600) as u8, (rem % 3600 / 60) as u8, (rem % 60) as u8)
}

/// RFC 3339 UTC, as CycloneDX timestamps are written.
pub(crate) fn rfc3339(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(root: &Path) -> Vec<Entry> {
        std::fs::create_dir_all(root.join("tools/qpdf")).unwrap();
        std::fs::write(root.join("lighter"), b"elf").unwrap();
        std::fs::write(root.join("tools/qpdf/qpdf"), b"qpdf").unwrap();
        std::fs::write(root.join("README.txt"), b"read me").unwrap();
        let mut entries =
            tree(root, "lighter-1.0.0", &|p, _| p == "lighter" || p.starts_with("tools/") && !p.ends_with(".txt"))
                .unwrap();
        entries.push(Entry::bytes("lighter-1.0.0/channel", b"tar\n".to_vec(), MODE_FILE));
        entries
    }

    #[test]
    fn tars_are_sorted_owned_by_root_and_reproducible() {
        let root = crate::testutil::dir("archive-tar");
        let entries = sample(&root.join("in"));
        let a = write_tar(Vec::new(), entries.clone(), 1_700_000_000).unwrap();
        let mut reversed = entries;
        reversed.reverse();
        let b = write_tar(Vec::new(), reversed, 1_700_000_000).unwrap();
        assert_eq!(a, b, "entry order does not matter");
        let mut archive = tar::Archive::new(a.as_slice());
        let mut seen = Vec::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let header = entry.header();
            assert_eq!((header.uid().unwrap(), header.gid().unwrap(), header.mtime().unwrap()), (0, 0, 1_700_000_000));
            seen.push((entry.path().unwrap().to_string_lossy().into_owned(), header.mode().unwrap()));
        }
        assert_eq!(
            seen,
            [
                ("lighter-1.0.0/README.txt".to_owned(), 0o644),
                ("lighter-1.0.0/channel".to_owned(), 0o644),
                ("lighter-1.0.0/lighter".to_owned(), 0o755),
                ("lighter-1.0.0/tools/".to_owned(), 0o755),
                ("lighter-1.0.0/tools/qpdf/".to_owned(), 0o755),
                ("lighter-1.0.0/tools/qpdf/qpdf".to_owned(), 0o755),
            ]
        );
        assert!(write_tar(Vec::new(), vec![Entry::dir("a/../b")], 0).is_err());
        assert!(write_tar(Vec::new(), vec![Entry::dir("a"), Entry::dir("a")], 0).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn tar_xz_and_zip_round_trip() {
        let root = crate::testutil::dir("archive-xz-zip");
        let entries = sample(&root.join("in"));
        let file = root.join("out.tar.xz");
        write_tar_xz(&file, entries.clone(), 0).unwrap();
        let reader = lzma_rust2::XzReader::new(std::fs::File::open(&file).unwrap(), true);
        let mut archive = tar::Archive::new(reader);
        let mut names: Vec<String> =
            archive.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names.len(), 6);

        let zip =
            write_zip(std::io::Cursor::new(Vec::new()), entries.clone(), 1_700_000_000, true).unwrap().into_inner();
        let again = write_zip(std::io::Cursor::new(Vec::new()), entries, 1_700_000_000, true).unwrap().into_inner();
        assert_eq!(zip, again);
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
        let mut lighter = archive.by_name("lighter-1.0.0/lighter").unwrap();
        assert_eq!(lighter.compression(), zip::CompressionMethod::Stored);
        assert_eq!(lighter.unix_mode().map(|m| m & 0o777), Some(0o755));
        let mut text = String::new();
        lighter.read_to_string(&mut text).unwrap();
        assert_eq!(text, "elf");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn civil_time_is_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_797_021_924), "2026-12-11T20:45:24Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }
}
