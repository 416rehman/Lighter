//! The `.deb` writer: an `ar` archive of `debian-binary`,
//! `control.tar.xz` and `data.tar.xz`, every member owned by root with `SOURCE_DATE_EPOCH` as
//! its time, so the same dist folder gives the same bytes on any host, without `dpkg-deb`.
//!
//! The package has no maintainer scripts: dpkg's triggers for the desktop database, the icon
//! cache and the MIME database refresh them, and `lighter-serve` is installed disabled.

use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::package::archive::{self, Entry, Kind, MODE_FILE, Source};
use crate::package::{LINUX_PACKAGE, PUBLISHER, Version};

/// What the control file says that the dist folder does not.
#[derive(Debug, Clone)]
pub struct Control<'a> {
    pub version: &'a Version,
    /// `amd64` or `arm64`.
    pub arch: &'static str,
    /// `The Lighter Authors <address>` (D11).
    pub maintainer: &'a str,
    pub homepage: &'a str,
    pub bugs: &'a str,
}

/// Writes the package of `entries` (the installed tree, as [`super::layout::Sources::usr`]
/// gives it) to `out`. `templates` is `packaging/linux/deb`.
pub fn write(out: &Path, templates: &Path, control: &Control<'_>, entries: Vec<Entry>, mtime: u64) -> Result<()> {
    let version = format!("{}-1", control.version.package());
    let mut data = entries;
    data.push(Entry::bytes(
        format!("usr/share/doc/{LINUX_PACKAGE}/copyright"),
        fill_template(templates, "copyright", control, &version, 0)?,
        MODE_FILE,
    ));
    data.push(Entry::bytes(
        format!("usr/share/doc/{LINUX_PACKAGE}/changelog.Debian.gz"),
        changelog(control, &version, mtime)?,
        MODE_FILE,
    ));
    let data = super::layout::with_parents(data);

    let mut sums = String::new();
    let mut conffiles = String::new();
    let mut installed_kib = 0u64;
    let mut sorted: Vec<&Entry> = data.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    for entry in &sorted {
        match &entry.kind {
            Kind::File { source, .. } => {
                let (digest, size) = md5_of(source).with_context(|| format!("hashing {}", entry.path))?;
                sums.push_str(&format!("{}  {}\n", hex(&digest), entry.path));
                installed_kib += size.div_ceil(1024);
                if entry.path.starts_with("etc/") {
                    conffiles.push_str(&format!("/{}\n", entry.path));
                }
            }
            // dpkg-gencontrol counts every other inode as 1 KiB.
            Kind::Dir | Kind::Symlink { .. } => installed_kib += 1,
        }
    }

    let control_text = fill_template(templates, "control", control, &version, installed_kib)?;
    check_control(&control_text)?;
    let mut control_entries = vec![
        Entry::dir("."),
        Entry::bytes("./control", control_text, MODE_FILE),
        Entry::bytes("./md5sums", sums, MODE_FILE),
    ];
    if !conffiles.is_empty() {
        control_entries.push(Entry::bytes("./conffiles", conffiles, MODE_FILE));
    }
    let control_tar = tar_xz(control_entries, mtime)?;

    let data_tar = {
        let mut entries: Vec<Entry> = vec![Entry::dir(".")];
        entries.extend(data.into_iter().map(|mut e| {
            e.path = format!("./{}", e.path);
            e
        }));
        tar_xz(entries, mtime)?
    };

    let file = std::fs::File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let mut ar = ar::Builder::new(std::io::BufWriter::new(file));
    for (name, bytes) in
        [("debian-binary", b"2.0\n".to_vec()), ("control.tar.xz", control_tar), ("data.tar.xz", data_tar)]
    {
        let mut header = ar::Header::new(name.as_bytes().to_vec(), bytes.len() as u64);
        header.set_mtime(mtime);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mode(0o100_644);
        ar.append(&header, bytes.as_slice()).with_context(|| format!("adding {name} to {}", out.display()))?;
    }
    ar.into_inner()?.flush().with_context(|| format!("writing {}", out.display()))?;
    Ok(())
}

fn tar_xz(entries: Vec<Entry>, mtime: u64) -> Result<Vec<u8>> {
    let encoder = archive::xz(Vec::new())?;
    let encoder = archive::write_tar(encoder, entries, mtime)?;
    encoder.finish().context("compressing a .deb member")
}

fn fill_template(dir: &Path, name: &str, control: &Control<'_>, version: &str, installed_kib: u64) -> Result<String> {
    let path = dir.join(name);
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let kib = installed_kib.to_string();
    super::layout::fill(
        &text.replace("\r\n", "\n"),
        &[
            ("VERSION", version),
            ("ARCH", control.arch),
            ("MAINTAINER", control.maintainer),
            ("INSTALLED_SIZE", &kib),
            ("HOMEPAGE", control.homepage),
            ("BUGS", control.bugs),
        ],
    )
    .with_context(|| format!("filling {}", path.display()))
}

/// The control file must be what dpkg parses: `Field: value` lines, continuation lines
/// starting with a space, no blank line inside, one trailing newline.
fn check_control(text: &str) -> Result<()> {
    ensure!(text.ends_with('\n') && !text.ends_with("\n\n"), "the control file must end with exactly one newline");
    ensure!(!text.contains('\r'), "the control file has a carriage return");
    for line in text.lines() {
        ensure!(!line.is_empty(), "the control file has a blank line");
        if !line.starts_with(' ') {
            let (field, value) = line.split_once(':').with_context(|| format!("not a control field: {line}"))?;
            ensure!(
                !field.is_empty() && field.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "bad control field name {field:?}"
            );
            ensure!(value.starts_with(' ') && !value.trim().is_empty(), "the control field {field} is empty");
        }
    }
    Ok(())
}

/// `changelog.Debian.gz`, which Debian policy requires of every binary package with a Debian
/// revision: one entry pointing at the release notes. Compressed as `gzip -9n` does.
fn changelog(control: &Control<'_>, version: &str, mtime: u64) -> Result<Vec<u8>> {
    let text = format!(
        "{LINUX_PACKAGE} ({version}) stable; urgency=medium\n\n  * Lighter {}\n    {}/releases/tag/{}\n\n -- {}  {}\n",
        control.version,
        control.homepage,
        control.version.tag(),
        control.maintainer,
        rfc2822(mtime),
    );
    let mut gz = flate2::GzBuilder::new().mtime(0).write(Vec::new(), flate2::Compression::best());
    gz.write_all(text.as_bytes())?;
    Ok(gz.finish()?)
}

/// `Thu, 01 Jan 2026 00:00:00 +0000`, the date format of Debian changelogs.
pub fn rfc2822(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (year, month, day, hour, minute, second) = archive::civil(secs);
    let weekday = DAYS[(secs / 86_400 % 7) as usize];
    format!("{weekday}, {day:02} {} {year} {hour:02}:{minute:02}:{second:02} +0000", MONTHS[usize::from(month) - 1])
}

/// `The Lighter Authors <address>` for the `Maintainer` field (D11): `LIGHTER_MAINTAINER` when
/// set (an address, or a whole `Name <address>`); otherwise the repository owner's GitHub
/// no-reply address, with the numeric account id GitHub Actions provides when there is one.
pub fn maintainer(owner: &str) -> Result<(String, Option<String>)> {
    if let Ok(value) = std::env::var("LIGHTER_MAINTAINER") {
        let value = value.trim();
        ensure!(value.contains('@'), "LIGHTER_MAINTAINER must be an e-mail address or `Name <address>`, not {value:?}");
        let full = if value.contains('<') { value.to_owned() } else { format!("{PUBLISHER} <{value}>") };
        ensure!(full.ends_with('>') && !full.contains('\n'), "LIGHTER_MAINTAINER {value:?} is not `Name <address>`");
        return Ok((full, None));
    }
    let id = std::env::var("GITHUB_REPOSITORY_OWNER_ID").ok().filter(|id| !id.is_empty());
    let same_owner = std::env::var("GITHUB_REPOSITORY_OWNER").map_or(true, |o| o.eq_ignore_ascii_case(owner));
    Ok(match id {
        Some(id) if same_owner && id.chars().all(|c| c.is_ascii_digit()) => {
            (format!("{PUBLISHER} <{id}+{owner}@users.noreply.github.com>"), None)
        }
        _ => (
            format!("{PUBLISHER} <{owner}@users.noreply.github.com>"),
            Some(format!(
                "the .deb Maintainer is {owner}@users.noreply.github.com; CI adds the account id \
                 (GITHUB_REPOSITORY_OWNER_ID), and LIGHTER_MAINTAINER sets any other address"
            )),
        ),
    })
}

fn md5_of(source: &Source) -> Result<([u8; 16], u64)> {
    let mut md5 = Md5::new();
    match source {
        Source::Bytes(bytes) => md5.update(bytes),
        Source::File(path) => {
            let mut file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                md5.update(&buf[..n]);
            }
        }
    }
    let size = md5.length;
    Ok((md5.finish(), size))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// MD5 (RFC 1321), only for dpkg's `md5sums` file, which names no other digest.
struct Md5 {
    state: [u32; 4],
    buffer: Vec<u8>,
    length: u64,
}

const SHIFTS: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
    4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15,
    21,
];

impl Md5 {
    fn new() -> Md5 {
        Md5 { state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476], buffer: Vec::with_capacity(64), length: 0 }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.length += data.len() as u64;
        if !self.buffer.is_empty() {
            let take = (64 - self.buffer.len()).min(data.len());
            self.buffer.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buffer.len() == 64 {
                let block: [u8; 64] = self.buffer[..].try_into().expect("64 bytes");
                self.block(&block);
                self.buffer.clear();
            }
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            self.block(chunk.try_into().expect("64 bytes"));
        }
        self.buffer.extend_from_slice(chunks.remainder());
    }

    fn finish(mut self) -> [u8; 16] {
        let bits = self.length.wrapping_mul(8);
        let mut tail = std::mem::take(&mut self.buffer);
        tail.push(0x80);
        while tail.len() % 64 != 56 {
            tail.push(0);
        }
        tail.extend_from_slice(&bits.to_le_bytes());
        for chunk in tail.chunks_exact(64) {
            self.block(chunk.try_into().expect("64 bytes"));
        }
        let mut out = [0u8; 16];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn block(&mut self, block: &[u8; 64]) {
        let words: [u32; 16] =
            std::array::from_fn(|i| u32::from_le_bytes(block[i * 4..i * 4 + 4].try_into().expect("4 bytes")));
        let [mut a, mut b, mut c, mut d] = self.state;
        // K[i] = floor(|sin(i + 1)| * 2^32), RFC 1321 §3.4. The same 64 constants apply
        // to every block, including the hundreds of MiB of bundled executables.
        static K: std::sync::LazyLock<[u32; 64]> = std::sync::LazyLock::new(|| {
            std::array::from_fn(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32)
        });
        for (i, &shift) in SHIFTS.iter().enumerate() {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let rotated = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(words[g]).rotate_left(shift);
            (a, b, c, d) = (d, b.wrapping_add(rotated), b, c);
        }
        for (s, v) in self.state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md5_hex(data: &[u8]) -> String {
        let mut md5 = Md5::new();
        md5.update(data);
        hex(&md5.finish())
    }

    #[test]
    fn md5_matches_rfc_1321() {
        // RFC 1321 appendix A.5.
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
        assert_eq!(md5_hex(b"abcdefghijklmnopqrstuvwxyz"), "c3fcd3d76192e4007dfb496cca67e13b");
        assert_eq!(
            md5_hex(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    #[test]
    fn md5_is_the_same_in_any_pieces() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let whole = md5_hex(&data);
        let mut md5 = Md5::new();
        for piece in data.chunks(37) {
            md5.update(piece);
        }
        assert_eq!(hex(&md5.finish()), whole);
    }

    #[test]
    fn changelog_dates_are_rfc_2822() {
        assert_eq!(rfc2822(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        assert_eq!(rfc2822(1_767_225_600), "Thu, 01 Jan 2026 00:00:00 +0000");
        assert_eq!(rfc2822(1_781_270_100), "Fri, 12 Jun 2026 13:15:00 +0000");
    }

    #[test]
    fn control_files_are_checked() {
        assert!(check_control("Package: a\nDescription: b\n c\n .\n d\n").is_ok());
        assert!(check_control("Package: a\n\nVersion: 1\n").is_err());
        assert!(check_control("Package: a").is_err());
        assert!(check_control("Package:\n").is_err());
        assert!(check_control("Package: a\r\n").is_err());
    }

    #[test]
    fn the_package_is_an_ar_archive_dpkg_reads() {
        let dir = crate::testutil::dir("linux-deb-writer");
        let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/linux/deb");
        let version = Version::parse("1.2.3-rc.1").unwrap();
        let control = Control {
            version: &version,
            arch: "amd64",
            maintainer: "The Lighter Authors <1+owner@users.noreply.github.com>",
            homepage: "https://github.com/owner/lighter",
            bugs: "https://github.com/owner/lighter/issues",
        };
        let entries = vec![
            Entry::bytes("usr/lib/lighter/lighter", b"\x7fELF".to_vec(), archive::MODE_EXECUTABLE),
            Entry::symlink("usr/bin/lighter", "../lib/lighter/lighter"),
            Entry::bytes("etc/xdg/autostart/x.desktop", b"[Desktop Entry]\n".to_vec(), MODE_FILE),
        ];
        let out = dir.join("test.deb");
        write(&out, &templates, &control, entries.clone(), 1_767_225_600).unwrap();
        let first = std::fs::read(&out).unwrap();
        write(&out, &templates, &control, entries, 1_767_225_600).unwrap();
        assert_eq!(first, std::fs::read(&out).unwrap(), "the same inputs give the same bytes");

        let mut ar = ar::Archive::new(first.as_slice());
        let mut members = Vec::new();
        while let Some(member) = ar.next_entry() {
            let mut member = member.unwrap();
            let name = String::from_utf8(member.header().identifier().to_vec()).unwrap();
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes).unwrap();
            members.push((name, bytes));
        }
        let names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["debian-binary", "control.tar.xz", "data.tar.xz"]);
        assert_eq!(members[0].1, b"2.0\n");

        let files = |bytes: &[u8]| -> Vec<(String, Vec<u8>)> {
            let mut tar = tar::Archive::new(lzma_rust2::XzReader::new(bytes, true));
            tar.entries()
                .unwrap()
                .map(|e| {
                    let mut e = e.unwrap();
                    // tar::Builder normalizes leading "./" on non-root entries.
                    let path = e.path().unwrap().to_string_lossy().trim_start_matches("./").to_owned();
                    let mut data = Vec::new();
                    e.read_to_end(&mut data).unwrap();
                    (path, data)
                })
                .collect()
        };
        let control_files = files(&members[1].1);
        let control_text =
            String::from_utf8(control_files.iter().find(|(p, _)| p == "control").unwrap().1.clone()).unwrap();
        assert!(control_text.contains("Version: 1.2.3~rc.1-1\n"), "{control_text}");
        assert!(control_text.contains("Architecture: amd64\n"));
        assert!(control_text.contains("Maintainer: The Lighter Authors <1+owner@users.noreply.github.com>\n"));
        assert!(control_text.contains("Bugs: https://github.com/owner/lighter/issues\n"));
        let md5sums = &control_files.iter().find(|(p, _)| p == "md5sums").unwrap().1;
        assert!(String::from_utf8_lossy(md5sums).contains("  usr/lib/lighter/lighter\n"));
        let conffiles = &control_files.iter().find(|(p, _)| p == "conffiles").unwrap().1;
        assert_eq!(conffiles, b"/etc/xdg/autostart/x.desktop\n");

        let data = files(&members[2].1);
        let paths: Vec<&str> = data.iter().map(|(p, _)| p.as_str()).collect();
        assert!(matches!(paths[0], "." | ""));
        assert!(paths.contains(&"usr/bin/lighter"));
        assert!(paths.contains(&"usr/share/doc/lighter-app/copyright"));
        assert!(paths.contains(&"usr/share/doc/lighter-app/changelog.Debian.gz"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
