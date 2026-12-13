//! `GET /sessions/{id}/archive`: every result in one zip, streamed with an exact length.
//!
//! Entries are stored (results are already compressed), named as the downloads are but valid on
//! every platform (duplicates get ` (2)`), flagged UTF-8, dated in UTC with the exact Unix time in an extended-timestamp
//! field, and switch to ZIP64 only where sizes or offsets need it. Each file is read twice,
//! once for its CRC just before its header and once for its data, so nothing is buffered.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use tokio::sync::mpsc;

use crate::names::portable_name;

const LOCAL_SIG: u32 = 0x0403_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const EOCD64_SIG: u32 = 0x0606_4b50;
const LOCATOR64_SIG: u32 = 0x0706_4b50;
const FLAG_UTF8: u16 = 1 << 11;
const VERSION_STORE: u16 = 20;
const VERSION_ZIP64: u16 = 45;
const EXTENDED_TIME: u16 = 0x5455;
const ZIP64_EXTRA: u16 = 0x0001;
const U32_MAX: u64 = 0xFFFF_FFFF;
const CHUNK: usize = 256 << 10;

/// One file to put in the archive.
pub(crate) struct Source {
    pub name: String,
    pub path: PathBuf,
}

struct Entry {
    name: Vec<u8>,
    path: PathBuf,
    size: u64,
    unix_time: u32,
    dos_time: u16,
    dos_date: u16,
    offset: u64,
}

impl Entry {
    fn zip64_local(&self) -> bool {
        self.size >= U32_MAX
    }

    fn zip64_offset(&self) -> bool {
        self.offset >= U32_MAX
    }

    fn local_len(&self) -> u64 {
        30 + self.name.len() as u64 + 9 + if self.zip64_local() { 20 } else { 0 }
    }

    fn central_extra(&self) -> Vec<u8> {
        let mut x = Vec::with_capacity(9 + 28);
        x.extend_from_slice(&EXTENDED_TIME.to_le_bytes());
        x.extend_from_slice(&5u16.to_le_bytes());
        x.push(1);
        x.extend_from_slice(&self.unix_time.to_le_bytes());
        let mut fields = Vec::new();
        if self.zip64_local() {
            fields.extend_from_slice(&self.size.to_le_bytes());
            fields.extend_from_slice(&self.size.to_le_bytes());
        }
        if self.zip64_offset() {
            fields.extend_from_slice(&self.offset.to_le_bytes());
        }
        if !fields.is_empty() {
            x.extend_from_slice(&ZIP64_EXTRA.to_le_bytes());
            x.extend_from_slice(&(fields.len() as u16).to_le_bytes());
            x.extend_from_slice(&fields);
        }
        x
    }

    fn local_header(&self, crc: u32) -> Vec<u8> {
        let zip64 = self.zip64_local();
        let mut h = Vec::with_capacity(self.local_len() as usize);
        put32(&mut h, LOCAL_SIG);
        put16(&mut h, if zip64 { VERSION_ZIP64 } else { VERSION_STORE });
        put16(&mut h, FLAG_UTF8);
        put16(&mut h, 0);
        put16(&mut h, self.dos_time);
        put16(&mut h, self.dos_date);
        put32(&mut h, crc);
        let size32 = if zip64 { U32_MAX as u32 } else { self.size as u32 };
        put32(&mut h, size32);
        put32(&mut h, size32);
        put16(&mut h, self.name.len() as u16);
        put16(&mut h, 9 + if zip64 { 20 } else { 0 });
        h.extend_from_slice(&self.name);
        put16(&mut h, EXTENDED_TIME);
        put16(&mut h, 5);
        h.push(1);
        put32(&mut h, self.unix_time);
        if zip64 {
            put16(&mut h, ZIP64_EXTRA);
            put16(&mut h, 16);
            put64(&mut h, self.size);
            put64(&mut h, self.size);
        }
        h
    }

    fn central_header(&self, crc: u32) -> Vec<u8> {
        let extra = self.central_extra();
        let zip64 = self.zip64_local() || self.zip64_offset();
        let mut h = Vec::with_capacity(46 + self.name.len() + extra.len());
        put32(&mut h, CENTRAL_SIG);
        put16(&mut h, VERSION_ZIP64);
        put16(&mut h, if zip64 { VERSION_ZIP64 } else { VERSION_STORE });
        put16(&mut h, FLAG_UTF8);
        put16(&mut h, 0);
        put16(&mut h, self.dos_time);
        put16(&mut h, self.dos_date);
        put32(&mut h, crc);
        let size32 = if self.zip64_local() { U32_MAX as u32 } else { self.size as u32 };
        put32(&mut h, size32);
        put32(&mut h, size32);
        put16(&mut h, self.name.len() as u16);
        put16(&mut h, extra.len() as u16);
        put16(&mut h, 0);
        put16(&mut h, 0);
        put16(&mut h, 0);
        put32(&mut h, 0);
        put32(&mut h, if self.zip64_offset() { U32_MAX as u32 } else { self.offset as u32 });
        h.extend_from_slice(&self.name);
        h.extend_from_slice(&extra);
        h
    }
}

fn put16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

/// A planned archive: entries with offsets, and its exact length.
pub(crate) struct Archive {
    entries: Vec<Entry>,
    central_offset: u64,
    central_len: u64,
    total: u64,
}

impl Archive {
    /// Reads sizes and times and lays the archive out. Blocking.
    pub fn plan(sources: Vec<Source>) -> io::Result<Archive> {
        let mut seen = HashSet::new();
        let mut entries = Vec::with_capacity(sources.len());
        let mut offset = 0u64;
        for s in sources {
            let meta = std::fs::metadata(&s.path)?;
            let modified = meta.modified().unwrap_or_else(|_| SystemTime::now());
            let secs = modified.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let (dos_date, dos_time) = dos_datetime(secs);
            let name = unique_name(&portable_name(&s.name), &mut seen).into_bytes();
            let e = Entry {
                name,
                path: s.path,
                size: meta.len(),
                unix_time: secs.min(u64::from(u32::MAX)) as u32,
                dos_time,
                dos_date,
                offset,
            };
            offset += e.local_len() + e.size;
            entries.push(e);
        }
        let central_len: u64 = entries.iter().map(|e| 46 + e.name.len() as u64 + e.central_extra().len() as u64).sum();
        let mut a = Archive { entries, central_offset: offset, central_len, total: 0 };
        a.total = offset + central_len + a.end_len();
        Ok(a)
    }

    fn zip64_end(&self) -> bool {
        self.entries.len() >= 0xFFFF || self.central_offset >= U32_MAX || self.central_len >= U32_MAX
    }

    fn end_len(&self) -> u64 {
        22 + if self.zip64_end() { 56 + 20 } else { 0 }
    }

    pub fn len(&self) -> u64 {
        self.total
    }

    fn end_records(&self) -> Vec<u8> {
        let mut h = Vec::new();
        let n = self.entries.len() as u64;
        let end64_offset = self.central_offset + self.central_len;
        if self.zip64_end() {
            put32(&mut h, EOCD64_SIG);
            put64(&mut h, 44);
            put16(&mut h, VERSION_ZIP64);
            put16(&mut h, VERSION_ZIP64);
            put32(&mut h, 0);
            put32(&mut h, 0);
            put64(&mut h, n);
            put64(&mut h, n);
            put64(&mut h, self.central_len);
            put64(&mut h, self.central_offset);
            put32(&mut h, LOCATOR64_SIG);
            put32(&mut h, 0);
            put64(&mut h, end64_offset);
            put32(&mut h, 1);
        }
        put32(&mut h, EOCD_SIG);
        put16(&mut h, 0);
        put16(&mut h, 0);
        let n16 = n.min(0xFFFF) as u16;
        put16(&mut h, n16);
        put16(&mut h, n16);
        put32(&mut h, self.central_len.min(U32_MAX) as u32);
        put32(&mut h, self.central_offset.min(U32_MAX) as u32);
        put16(&mut h, 0);
        h
    }

    /// Streams the archive; stops early if the client goes away or a file changed size. `keep`
    /// lives until the last byte is sent (it holds the session's files in place).
    pub fn into_body(self, keep: impl Send + 'static) -> Body {
        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(4);
        tokio::task::spawn_blocking(move || {
            let _keep = keep;
            if let Err(e) = self.write(&tx) {
                tracing::warn!(error = %e, "archive download stopped");
                let _ = tx.blocking_send(Err(e));
            }
        });
        Body::from_stream(tokio_stream_from(rx))
    }

    fn write(&self, tx: &mpsc::Sender<io::Result<Bytes>>) -> io::Result<()> {
        let send =
            |b: Vec<u8>| tx.blocking_send(Ok(Bytes::from(b))).map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe));
        let mut crcs = Vec::with_capacity(self.entries.len());
        let mut buf = vec![0u8; CHUNK];
        for e in &self.entries {
            let crc = crc_of(&e.path, e.size, &mut buf)?;
            crcs.push(crc);
            send(e.local_header(crc))?;
            let mut f = File::open(&e.path)?;
            let mut left = e.size;
            while left > 0 {
                let want = (left.min(CHUNK as u64)) as usize;
                let n = f.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "a result changed while it was being zipped",
                    ));
                }
                left -= n as u64;
                send(buf[..n].to_vec())?;
            }
        }
        let mut central = Vec::with_capacity(self.central_len.min(64 << 20) as usize);
        for (e, &crc) in self.entries.iter().zip(&crcs) {
            central.extend_from_slice(&e.central_header(crc));
            if central.len() >= CHUNK {
                send(std::mem::take(&mut central))?;
            }
        }
        central.extend_from_slice(&self.end_records());
        send(central)
    }
}

fn tokio_stream_from(
    mut rx: mpsc::Receiver<io::Result<Bytes>>,
) -> impl futures_util::Stream<Item = io::Result<Bytes>> + Send + 'static {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

fn crc_of(path: &PathBuf, size: u64, buf: &mut [u8]) -> io::Result<u32> {
    let mut f = File::open(path)?;
    let mut h = crc32fast::Hasher::new();
    let mut total = 0u64;
    loop {
        let n = f.read(buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        h.update(&buf[..n]);
    }
    if total != size {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "a result changed while it was being zipped"));
    }
    Ok(h.finalize())
}

/// `name`, or `stem (2).ext`, `stem (3).ext`… when an entry of that name (ignoring case) exists.
fn unique_name(name: &str, seen: &mut HashSet<String>) -> String {
    if seen.insert(name.to_lowercase()) {
        return name.to_owned();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (2u64..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|candidate| seen.insert(candidate.to_lowercase()))
        .unwrap_or_else(|| name.to_owned())
}

/// MS-DOS date and time (UTC; 1980-2107, clamped) of a Unix time.
fn dos_datetime(unix: u64) -> (u16, u16) {
    let days = (unix / 86_400) as i64;
    let rem = unix % 86_400;
    let (y, m, d) = civil_from_days(days);
    if y < 1980 {
        return ((1 << 5) | 1, 0);
    }
    if y > 2107 {
        return (((127u16) << 9) | (12 << 5) | 31, (23 << 11) | (59 << 5) | 29);
    }
    let date = (((y - 1980) as u16) << 9) | ((m as u16) << 5) | d as u16;
    let (hh, mm, ss) = (rem / 3600, rem % 3600 / 60, rem % 60);
    let time = ((hh as u16) << 11) | ((mm as u16) << 5) | (ss / 2) as u16;
    (date, time)
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian (H. Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_convert() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        // 2024-02-29 13:45:58 UTC
        let (date, time) = dos_datetime(1_709_214_358);
        assert_eq!(date, ((2024 - 1980) << 9) | (2 << 5) | 29);
        assert_eq!(time, (13 << 11) | (45 << 5) | 29);
        assert_eq!(dos_datetime(0).0, (1 << 5) | 1);
    }

    #[test]
    fn entries_are_named_portably() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        std::fs::write(&path, b"{}").unwrap();
        let a = Archive::plan(vec![
            Source { name: "C:con.json".into(), path: path.clone() },
            Source { name: "C_con.json".into(), path: path.clone() },
            Source { name: "a:b?.json".into(), path },
        ])
        .unwrap();
        let names: Vec<&[u8]> = a.entries.iter().map(|e| e.name.as_slice()).collect();
        assert_eq!(names, [&b"C_con.json"[..], b"C_con (2).json", b"a_b_.json"]);
    }

    #[test]
    fn duplicate_names_are_numbered() {
        let mut seen = HashSet::new();
        assert_eq!(unique_name("a.webp", &mut seen), "a.webp");
        assert_eq!(unique_name("A.webp", &mut seen), "A (2).webp");
        assert_eq!(unique_name("a.webp", &mut seen), "a (3).webp");
        assert_eq!(unique_name("README", &mut seen), "README");
        assert_eq!(unique_name("readme", &mut seen), "readme (2)");
    }
}
