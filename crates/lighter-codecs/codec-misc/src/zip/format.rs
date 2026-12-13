//! ZIP (APPNOTE 6.3.10) reading and writing: end-of-central-directory search, zip64, central
//! and local headers, data descriptors, extra fields. Every offset and length is checked against
//! the file before it is used.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Write};

use lighter_plugin_sdk::CodecError;

use crate::common::{GIB, MIB, corrupt, limit};

const LOCAL_SIG: u32 = 0x0403_4B50;
const CENTRAL_SIG: u32 = 0x0201_4B50;
const EOCD_SIG: u32 = 0x0605_4B50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4B50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4B50;
const DESCRIPTOR_SIG: u32 = 0x0807_4B50;

const ZIP64_EXTRA: u16 = 0x0001;
const UNICODE_PATH_EXTRA: u16 = 0x7075;

pub(crate) const FLAG_ENCRYPTED: u16 = 1;
pub(crate) const FLAG_DESCRIPTOR: u16 = 1 << 3;
pub(crate) const FLAG_STRONG_ENCRYPTION: u16 = 1 << 6;
pub(crate) const FLAG_UTF8: u16 = 1 << 11;
pub(crate) const FLAG_MASKED_HEADERS: u16 = 1 << 13;

pub(crate) const METHOD_STORED: u16 = 0;
pub(crate) const METHOD_DEFLATE: u16 = 8;
pub(crate) const METHOD_AES: u16 = 99;

/// The central directory is read into memory; larger ones are refused.
const MAX_CENTRAL_DIRECTORY: u64 = 512 * MIB;
const MAX_ENTRIES: u64 = 1 << 20;
/// An entry may expand more than this only while it stays under [`RATIO_FREE`].
pub(crate) const MAX_ENTRY_RATIO: u64 = 200;
const RATIO_FREE: u64 = 64 * MIB;
/// Total uncompressed bytes of the entries that get decompressed.
fn total_cap(archive_len: u64) -> u64 {
    archive_len.saturating_mul(MAX_ENTRY_RATIO).max(GIB)
}

/// Random access to the archive bytes (memory or a file shared across threads).
pub(crate) enum Source<'a> {
    Memory(&'a [u8]),
    File(File, u64),
}

impl Source<'_> {
    pub(crate) fn len(&self) -> u64 {
        match self {
            Source::Memory(bytes) => bytes.len() as u64,
            Source::File(_, len) => *len,
        }
    }

    pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), CodecError> {
        let end = offset.checked_add(buf.len() as u64).filter(|&end| end <= self.len());
        if end.is_none() {
            return Err(corrupt("ZIP structure points past the end of the file"));
        }
        match self {
            Source::Memory(bytes) => {
                buf.copy_from_slice(&bytes[offset as usize..offset as usize + buf.len()]);
                Ok(())
            }
            Source::File(file, _) => read_exact_at(file, offset, buf).map_err(CodecError::from),
        }
    }

    pub(crate) fn bytes(&self, offset: u64, len: u64) -> Result<Cow<'_, [u8]>, CodecError> {
        if let Source::Memory(bytes) = self {
            let end = offset.checked_add(len).filter(|&end| end <= bytes.len() as u64);
            return match end {
                Some(end) => Ok(Cow::Borrowed(&bytes[offset as usize..end as usize])),
                None => Err(corrupt("ZIP structure points past the end of the file")),
            };
        }
        let len = usize::try_from(len).map_err(|_| limit("ZIP entry is too large to load"))?;
        let mut buf = vec![0u8; len];
        self.read_at(offset, &mut buf)?;
        Ok(Cow::Owned(buf))
    }

    /// A sequential reader over `[offset, offset + len)`.
    pub(crate) fn region(&self, offset: u64, len: u64) -> Region<'_> {
        Region { source: self, offset, left: len }
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(file, buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

pub(crate) struct Region<'a> {
    source: &'a Source<'a>,
    offset: u64,
    left: u64,
}

impl Read for Region<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (buf.len() as u64).min(self.left) as usize;
        if n == 0 {
            return Ok(0);
        }
        self.source.read_at(self.offset, &mut buf[..n]).map_err(crate::common::to_io)?;
        self.offset += n as u64;
        self.left -= n as u64;
        Ok(n)
    }
}

/// One entry, from its central record and its local header.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub(crate) made_by: u16,
    pub(crate) version_needed: u16,
    pub(crate) flags: u16,
    pub(crate) method: u16,
    pub(crate) time: u16,
    pub(crate) date: u16,
    pub(crate) crc: u32,
    pub(crate) compressed: u64,
    pub(crate) size: u64,
    pub(crate) name: Vec<u8>,
    pub(crate) central_extra: Vec<u8>,
    pub(crate) comment: Vec<u8>,
    pub(crate) internal_attrs: u16,
    pub(crate) external_attrs: u32,
    pub(crate) local_offset: u64,
    pub(crate) local_extra: Vec<u8>,
    pub(crate) data_offset: u64,
    /// Bytes after the data (data descriptor), 0 when absent.
    pub(crate) descriptor_len: u64,
}

impl Entry {
    pub(crate) fn encrypted(&self) -> bool {
        self.flags & (FLAG_ENCRYPTED | FLAG_STRONG_ENCRYPTION) != 0 || self.method == METHOD_AES
    }

    /// Entries whose content Lighter decodes: unencrypted Stored or Deflate.
    pub(crate) fn decodable(&self) -> bool {
        !self.encrypted() && matches!(self.method, METHOD_STORED | METHOD_DEFLATE)
    }

    /// End of the entry's bytes (local header, data and descriptor).
    pub(crate) fn end(&self) -> u64 {
        self.data_offset + self.compressed + self.descriptor_len
    }

    pub(crate) fn name_lossy(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }

    /// Bytes a verbatim copy of the entry takes: local header, data and descriptor.
    pub(crate) fn raw_len(&self) -> u64 {
        self.end() - self.local_offset
    }

    /// Length of the local header [`local_header`] writes for this entry.
    pub(crate) fn rewritten_header_len(&self, zip64: bool) -> u64 {
        30 + self.name.len() as u64 + without_zip64(&self.local_extra).len() as u64 + if zip64 { 20 } else { 0 }
    }
}

/// A parsed archive.
#[derive(Debug, Clone)]
pub(crate) struct Archive {
    pub(crate) entries: Vec<Entry>,
    pub(crate) comment: Vec<u8>,
    /// An APK Signature Scheme v2+ block sits between the entries and the central directory.
    pub(crate) apk_signing_block: bool,
}

/// Why an archive is not rewritten.
#[derive(Debug)]
pub(crate) enum ParseError {
    Invalid(CodecError),
    /// Valid, but a variant Lighter leaves untouched (split, embedded, masked headers).
    Decline(String),
}

impl From<CodecError> for ParseError {
    fn from(error: CodecError) -> Self {
        ParseError::Invalid(error)
    }
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3], b[i + 4], b[i + 5], b[i + 6], b[i + 7]])
}

/// Iterates `(id, data)` of well-formed extra fields; the malformed tail (zipalign pads with
/// raw zeros) is returned separately so it can be kept verbatim.
pub(crate) fn extra_fields(extra: &[u8]) -> (Vec<(u16, &[u8])>, &[u8]) {
    let mut fields = Vec::new();
    let mut rest = extra;
    while rest.len() >= 4 {
        let id = u16_at(rest, 0);
        let len = usize::from(u16_at(rest, 2));
        if rest.len() < 4 + len {
            break;
        }
        fields.push((id, &rest[4..4 + len]));
        rest = &rest[4 + len..];
    }
    (fields, rest)
}

/// The extra block without its zip64 field (rewritten from the real sizes when needed).
pub(crate) fn without_zip64(extra: &[u8]) -> Vec<u8> {
    let (fields, tail) = extra_fields(extra);
    let mut out = Vec::with_capacity(extra.len());
    for (id, data) in fields {
        if id != ZIP64_EXTRA {
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&(data.len() as u16).to_le_bytes());
            out.extend_from_slice(data);
        }
    }
    out.extend_from_slice(tail);
    out
}

/// Locates the end-of-central-directory record; the archive comment must end exactly at EOF.
fn find_eocd(source: &Source<'_>) -> Result<(u64, Vec<u8>), CodecError> {
    let len = source.len();
    if len < 22 {
        return Err(corrupt("file is too small to be a ZIP archive"));
    }
    let tail_len = len.min(22 + 65_535);
    let tail = source.bytes(len - tail_len, tail_len)?;
    for i in (0..=tail.len() - 22).rev() {
        if u32_at(&tail, i) == EOCD_SIG && i + 22 + usize::from(u16_at(&tail, i + 20)) == tail.len() {
            return Ok((len - tail_len + i as u64, tail[i..].to_vec()));
        }
    }
    Err(corrupt("ZIP end-of-central-directory record not found (the file is truncated or not a ZIP)"))
}

pub(crate) fn parse(source: &Source<'_>) -> Result<Archive, ParseError> {
    let (eocd_pos, eocd) = find_eocd(source)?;
    let disk = u16_at(&eocd, 4);
    let cd_disk = u16_at(&eocd, 6);
    let mut entries_here = u64::from(u16_at(&eocd, 8));
    let mut entries_total = u64::from(u16_at(&eocd, 10));
    let mut cd_size = u64::from(u32_at(&eocd, 12));
    let mut cd_offset = u64::from(u32_at(&eocd, 16));
    let comment = eocd[22..].to_vec();
    let mut cd_end = eocd_pos;

    if eocd_pos >= 20 {
        let mut locator = [0u8; 20];
        source.read_at(eocd_pos - 20, &mut locator)?;
        if u32_at(&locator, 0) == ZIP64_LOCATOR_SIG {
            if u32_at(&locator, 16) > 1 || u32_at(&locator, 4) != 0 {
                return Err(ParseError::Decline("split (multi-disk) archives are left unchanged".into()));
            }
            let record_pos = u64_at(&locator, 8);
            if record_pos.checked_add(56).is_none_or(|end| end > eocd_pos - 20) {
                return Err(corrupt("zip64 end-of-central-directory locator is invalid").into());
            }
            let mut record = [0u8; 56];
            source.read_at(record_pos, &mut record)?;
            if u32_at(&record, 0) != ZIP64_EOCD_SIG {
                return Err(corrupt("zip64 end-of-central-directory record is missing").into());
            }
            if u32_at(&record, 16) != 0 || u32_at(&record, 20) != 0 {
                return Err(ParseError::Decline("split (multi-disk) archives are left unchanged".into()));
            }
            entries_here = u64_at(&record, 24);
            entries_total = u64_at(&record, 32);
            cd_size = u64_at(&record, 40);
            cd_offset = u64_at(&record, 48);
            cd_end = record_pos;
        }
    }
    if disk != 0 || cd_disk != 0 || entries_here != entries_total {
        return Err(ParseError::Decline("split (multi-disk) archives are left unchanged".into()));
    }
    let cd_stop = cd_offset.checked_add(cd_size).ok_or_else(|| corrupt("ZIP central directory size overflows"))?;
    if cd_stop > cd_end {
        return Err(corrupt("ZIP central directory overlaps its end record").into());
    }
    if cd_stop < cd_end {
        return Err(ParseError::Decline(format!(
            "archive has {} bytes before it (self-extracting or embedded ZIP); left unchanged",
            cd_end - cd_stop
        )));
    }
    if cd_size > MAX_CENTRAL_DIRECTORY {
        return Err(limit("ZIP central directory is larger than 512 MiB").into());
    }
    if entries_total > MAX_ENTRIES || entries_total.saturating_mul(46) > cd_size {
        return Err(if entries_total > MAX_ENTRIES {
            ParseError::Invalid(limit("ZIP has more than 1,048,576 entries"))
        } else {
            ParseError::Invalid(corrupt("ZIP entry count does not fit its central directory"))
        });
    }

    let cd = source.bytes(cd_offset, cd_size)?;
    let mut entries = Vec::with_capacity(entries_total as usize);
    let mut pos = 0usize;
    for _ in 0..entries_total {
        let (entry, next) = parse_central(&cd, pos)?;
        if entry.flags & FLAG_MASKED_HEADERS != 0 {
            return Err(ParseError::Decline("ZIP with an encrypted central directory is left unchanged".into()));
        }
        entries.push(entry);
        pos = next;
    }
    if pos != cd.len() {
        return Err(corrupt("ZIP central directory has unexpected trailing data").into());
    }
    for entry in &mut entries {
        read_local(source, entry, cd_offset)?;
    }
    check_layout(&entries, cd_offset)?;
    check_names(&entries)?;
    let gap_start = entries.iter().map(Entry::end).max().unwrap_or(0);
    let apk_signing_block = cd_offset >= gap_start + 32 && {
        let mut magic = [0u8; 16];
        source.read_at(cd_offset - 16, &mut magic)?;
        &magic == b"APK Sig Block 42"
    };
    Ok(Archive { entries, comment, apk_signing_block })
}

fn parse_central(cd: &[u8], pos: usize) -> Result<(Entry, usize), CodecError> {
    let truncated = || corrupt("ZIP central directory is truncated");
    let fixed = cd.get(pos..pos + 46).ok_or_else(truncated)?;
    if u32_at(fixed, 0) != CENTRAL_SIG {
        return Err(corrupt("ZIP central directory record is damaged"));
    }
    let name_len = usize::from(u16_at(fixed, 28));
    let extra_len = usize::from(u16_at(fixed, 30));
    let comment_len = usize::from(u16_at(fixed, 32));
    let start = pos + 46;
    let end = start + name_len + extra_len + comment_len;
    let var = cd.get(start..end).ok_or_else(truncated)?;
    let mut entry = Entry {
        made_by: u16_at(fixed, 4),
        version_needed: u16_at(fixed, 6),
        flags: u16_at(fixed, 8),
        method: u16_at(fixed, 10),
        time: u16_at(fixed, 12),
        date: u16_at(fixed, 14),
        crc: u32_at(fixed, 16),
        compressed: u64::from(u32_at(fixed, 20)),
        size: u64::from(u32_at(fixed, 24)),
        name: var[..name_len].to_vec(),
        central_extra: var[name_len..name_len + extra_len].to_vec(),
        comment: var[name_len + extra_len..].to_vec(),
        internal_attrs: u16_at(fixed, 36),
        external_attrs: u32_at(fixed, 38),
        local_offset: u64::from(u32_at(fixed, 42)),
        local_extra: Vec::new(),
        data_offset: 0,
        descriptor_len: 0,
    };
    if u16_at(fixed, 34) != 0 && u16_at(fixed, 34) != 0xFFFF {
        return Err(corrupt("ZIP entry starts on another disk"));
    }
    let need_size = entry.size == 0xFFFF_FFFF;
    let need_compressed = entry.compressed == 0xFFFF_FFFF;
    let need_offset = entry.local_offset == 0xFFFF_FFFF;
    if need_size || need_compressed || need_offset {
        let (fields, _) = extra_fields(&entry.central_extra);
        let data = fields
            .iter()
            .find(|(id, _)| *id == ZIP64_EXTRA)
            .map(|(_, d)| *d)
            .ok_or_else(|| corrupt("ZIP entry needs zip64 sizes but has no zip64 field"))?;
        let mut at = 0;
        let mut next = || -> Result<u64, CodecError> {
            let v =
                data.get(at..at + 8).map(|b| u64_at(b, 0)).ok_or_else(|| corrupt("ZIP zip64 field is truncated"))?;
            at += 8;
            Ok(v)
        };
        if need_size {
            entry.size = next()?;
        }
        if need_compressed {
            entry.compressed = next()?;
        }
        if need_offset {
            entry.local_offset = next()?;
        }
    }
    Ok((entry, end))
}

fn read_local(source: &Source<'_>, entry: &mut Entry, cd_offset: u64) -> Result<(), CodecError> {
    let mut fixed = [0u8; 30];
    if entry.local_offset.checked_add(30).is_none_or(|end| end > cd_offset) {
        return Err(corrupt(format!("ZIP entry \"{}\" points outside the archive", entry.name_lossy())));
    }
    source.read_at(entry.local_offset, &mut fixed)?;
    if u32_at(&fixed, 0) != LOCAL_SIG {
        return Err(corrupt(format!("ZIP local header of \"{}\" is damaged", entry.name_lossy())));
    }
    let name_len = u64::from(u16_at(&fixed, 26));
    let extra_len = u64::from(u16_at(&fixed, 28));
    let var = source.bytes(entry.local_offset + 30, name_len + extra_len)?;
    if var[..name_len as usize] != entry.name[..] {
        return Err(corrupt(format!(
            "ZIP local and central names of \"{}\" differ (a parser-confusion trick); refusing it",
            entry.name_lossy()
        )));
    }
    if u16_at(&fixed, 8) != entry.method {
        return Err(corrupt(format!("ZIP local and central methods of \"{}\" differ", entry.name_lossy())));
    }
    entry.local_extra = var[name_len as usize..].to_vec();
    entry.data_offset = entry.local_offset + 30 + name_len + extra_len;
    let data_end = entry
        .data_offset
        .checked_add(entry.compressed)
        .filter(|&end| end <= cd_offset)
        .ok_or_else(|| corrupt(format!("ZIP entry \"{}\" runs past the central directory", entry.name_lossy())))?;
    if u16_at(&fixed, 6) & FLAG_DESCRIPTOR != 0 {
        let wide = entry.size >= 0xFFFF_FFFF
            || entry.compressed >= 0xFFFF_FFFF
            || extra_fields(&entry.local_extra).0.iter().any(|(id, _)| *id == ZIP64_EXTRA);
        let mut probe = [0u8; 4];
        let available = cd_offset - data_end;
        let signed = available >= 4 && {
            source.read_at(data_end, &mut probe)?;
            u32_at(&probe, 0) == DESCRIPTOR_SIG
        };
        let body = if wide { 20 } else { 12 };
        let len = body + if signed { 4 } else { 0 };
        if available < len {
            return Err(corrupt(format!("ZIP data descriptor of \"{}\" is truncated", entry.name_lossy())));
        }
        let mut descriptor = [0u8; 24];
        source.read_at(data_end, &mut descriptor[..len as usize])?;
        let at = if signed { 4 } else { 0 };
        if u32_at(&descriptor, at) != entry.crc {
            return Err(corrupt(format!(
                "ZIP data descriptor of \"{}\" disagrees with the directory",
                entry.name_lossy()
            )));
        }
        entry.descriptor_len = len;
    }
    Ok(())
}

/// Entries must not overlap: overlapping entries are how non-recursive zip bombs expand.
fn check_layout(entries: &[Entry], cd_offset: u64) -> Result<(), CodecError> {
    let mut spans: Vec<(u64, u64)> = entries.iter().map(|e| (e.local_offset, e.end())).collect();
    spans.sort_unstable();
    for pair in spans.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(limit("ZIP entries overlap each other (a zip-bomb construction); refusing it"));
        }
    }
    if spans.last().is_some_and(|last| last.1 > cd_offset) {
        return Err(corrupt("ZIP entry data overlaps the central directory"));
    }
    Ok(())
}

/// Path traversal, absolute names and duplicates are refused.
fn check_names(entries: &[Entry]) -> Result<(), CodecError> {
    let mut seen = HashSet::with_capacity(entries.len());
    for entry in entries {
        if entry.flags & FLAG_UTF8 != 0 && std::str::from_utf8(&entry.name).is_err() {
            return Err(corrupt(format!("ZIP entry name \"{}\" is flagged UTF-8 but is not", entry.name_lossy())));
        }
        check_path(&entry.name)?;
        for (id, data) in extra_fields(&entry.central_extra).0.into_iter().chain(extra_fields(&entry.local_extra).0) {
            if id == UNICODE_PATH_EXTRA && data.len() > 5 {
                check_path(&data[5..])?;
            }
        }
        let normalized: Vec<&[u8]> =
            entry.name.split(|&c| c == b'/' || c == b'\\').filter(|part| !part.is_empty() && *part != b".").collect();
        if !seen.insert(normalized.join(&b'/')) {
            return Err(CodecError::Unsupported(format!(
                "ZIP contains \"{}\" more than once; refusing an archive whose extraction depends on the tool",
                entry.name_lossy()
            )));
        }
    }
    Ok(())
}

fn check_path(name: &[u8]) -> Result<(), CodecError> {
    let shown = String::from_utf8_lossy(name);
    if matches!(name.first(), Some(b'/' | b'\\'))
        || (name.len() >= 2 && name[1] == b':' && name[0].is_ascii_alphabetic())
    {
        return Err(CodecError::Unsupported(format!(
            "ZIP entry \"{shown}\" has an absolute path; refusing an archive that writes outside its folder"
        )));
    }
    if name.split(|&c| c == b'/' || c == b'\\').any(|part| part == b"..") {
        return Err(CodecError::Unsupported(format!(
            "ZIP entry \"{shown}\" climbs out of the archive folder (..); refusing it"
        )));
    }
    Ok(())
}

/// Refuses entries whose decoded size is out of proportion to the archive.
pub(crate) fn check_expansion(entries: &[Entry], archive_len: u64) -> Result<(), CodecError> {
    let mut total = 0u64;
    for entry in entries.iter().filter(|e| e.decodable()) {
        if entry.size > RATIO_FREE && entry.size / entry.compressed.max(1) > MAX_ENTRY_RATIO {
            return Err(limit(format!(
                "ZIP entry \"{}\" expands {}:1 to {}; refusing it as a likely zip bomb",
                entry.name_lossy(),
                entry.size / entry.compressed.max(1),
                lighter_plugin_sdk::bytesize::format_si(entry.size)
            )));
        }
        total = total.saturating_add(entry.size);
    }
    if total > total_cap(archive_len) {
        return Err(limit(format!(
            "ZIP contents total {}, over {MAX_ENTRY_RATIO}x the archive; refusing it as a likely zip bomb",
            lighter_plugin_sdk::bytesize::format_si(total)
        )));
    }
    Ok(())
}

/// Header fields of an entry as written.
#[derive(Debug, Clone)]
pub(crate) struct Written {
    pub(crate) offset: u64,
    pub(crate) version_needed: u16,
    pub(crate) flags: u16,
    pub(crate) method: u16,
    pub(crate) crc: u32,
    pub(crate) compressed: u64,
    pub(crate) size: u64,
}

fn put16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn clamp32(v: u64) -> u32 {
    u32::try_from(v).ok().filter(|&v| v != u32::MAX).unwrap_or(u32::MAX)
}

/// Whether a local header needs zip64 sizes.
pub(crate) fn local_zip64(size: u64, compressed: u64) -> bool {
    size >= 0xFFFF_FFFF || compressed >= 0xFFFF_FFFF
}

/// A new local header for a rewritten entry (no data descriptor). Fails when the extra block
/// has no room left for the zip64 sizes.
pub(crate) fn local_header(entry: &Entry, written: &Written) -> Result<Vec<u8>, CodecError> {
    let zip64 = local_zip64(written.size, written.compressed);
    let mut extra = without_zip64(&entry.local_extra);
    if zip64 {
        let mut field = Vec::with_capacity(20);
        put16(&mut field, ZIP64_EXTRA);
        put16(&mut field, 16);
        put64(&mut field, written.size);
        put64(&mut field, written.compressed);
        field.extend_from_slice(&extra);
        extra = field;
    }
    let mut out = Vec::with_capacity(30 + entry.name.len() + extra.len());
    put32(&mut out, LOCAL_SIG);
    put16(&mut out, written.version_needed);
    put16(&mut out, written.flags);
    put16(&mut out, written.method);
    put16(&mut out, entry.time);
    put16(&mut out, entry.date);
    put32(&mut out, written.crc);
    put32(&mut out, if zip64 { u32::MAX } else { written.compressed as u32 });
    put32(&mut out, if zip64 { u32::MAX } else { written.size as u32 });
    put16(&mut out, entry.name.len() as u16);
    put16(&mut out, extra_len(&extra)?);
    out.extend_from_slice(&entry.name);
    out.extend_from_slice(&extra);
    Ok(out)
}

fn extra_len(extra: &[u8]) -> Result<u16, CodecError> {
    u16::try_from(extra.len())
        .map_err(|_| CodecError::Unsupported("ZIP extra fields leave no room for the zip64 sizes".into()))
}

/// The central record of an entry with its new offset and sizes.
pub(crate) fn central_header(entry: &Entry, written: &Written) -> Result<Vec<u8>, CodecError> {
    let size = clamp32(written.size);
    let compressed = clamp32(written.compressed);
    let offset = clamp32(written.offset);
    let mut zip64 = Vec::new();
    for (clamped, value) in [(size, written.size), (compressed, written.compressed), (offset, written.offset)] {
        if clamped == u32::MAX {
            put64(&mut zip64, value);
        }
    }
    let mut extra = Vec::new();
    if !zip64.is_empty() {
        put16(&mut extra, ZIP64_EXTRA);
        put16(&mut extra, zip64.len() as u16);
        extra.extend_from_slice(&zip64);
    }
    extra.extend_from_slice(&without_zip64(&entry.central_extra));
    let extra_len = extra_len(&extra)?;
    let mut out = Vec::with_capacity(46 + entry.name.len() + extra.len() + entry.comment.len());
    put32(&mut out, CENTRAL_SIG);
    put16(&mut out, entry.made_by);
    put16(&mut out, written.version_needed);
    put16(&mut out, written.flags);
    put16(&mut out, written.method);
    put16(&mut out, entry.time);
    put16(&mut out, entry.date);
    put32(&mut out, written.crc);
    put32(&mut out, compressed);
    put32(&mut out, size);
    put16(&mut out, entry.name.len() as u16);
    put16(&mut out, extra_len);
    put16(&mut out, entry.comment.len() as u16);
    put16(&mut out, 0);
    put16(&mut out, entry.internal_attrs);
    put32(&mut out, entry.external_attrs);
    put32(&mut out, offset);
    out.extend_from_slice(&entry.name);
    out.extend_from_slice(&extra);
    out.extend_from_slice(&entry.comment);
    Ok(out)
}

/// Writes the end records (zip64 ones only when a value needs them).
pub(crate) fn write_end(
    out: &mut impl Write,
    entries: u64,
    cd_offset: u64,
    cd_size: u64,
    comment: &[u8],
) -> io::Result<()> {
    let zip64 = entries >= 0xFFFF || cd_offset >= 0xFFFF_FFFF || cd_size >= 0xFFFF_FFFF;
    let mut buf = Vec::with_capacity(22 + 76 + comment.len());
    if zip64 {
        let record_pos = cd_offset + cd_size;
        put32(&mut buf, ZIP64_EOCD_SIG);
        put64(&mut buf, 44);
        put16(&mut buf, 45);
        put16(&mut buf, 45);
        put32(&mut buf, 0);
        put32(&mut buf, 0);
        put64(&mut buf, entries);
        put64(&mut buf, entries);
        put64(&mut buf, cd_size);
        put64(&mut buf, cd_offset);
        put32(&mut buf, ZIP64_LOCATOR_SIG);
        put32(&mut buf, 0);
        put64(&mut buf, record_pos);
        put32(&mut buf, 1);
    }
    let count = if zip64 { 0xFFFF } else { entries as u16 };
    put32(&mut buf, EOCD_SIG);
    put16(&mut buf, 0);
    put16(&mut buf, 0);
    put16(&mut buf, count);
    put16(&mut buf, count);
    put32(&mut buf, clamp32(cd_size));
    put32(&mut buf, clamp32(cd_offset));
    put16(&mut buf, comment.len() as u16);
    buf.extend_from_slice(comment);
    out.write_all(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_fields_keep_malformed_tail() {
        let extra = [0x55, 0x54, 5, 0, 1, 2, 3, 4, 5, 0x01, 0x00, 8, 0, 9, 9, 9, 9, 9, 9, 9, 9, 0, 0, 0];
        assert_eq!(without_zip64(&extra), [0x55, 0x54, 5, 0, 1, 2, 3, 4, 5, 0, 0, 0]);
        let (fields, tail) = extra_fields(&extra);
        assert_eq!(fields.len(), 2);
        assert_eq!(tail, &[0, 0, 0]);
    }

    #[test]
    fn eocd_requires_exact_comment() {
        assert!(parse(&Source::Memory(b"PK\x05\x06")).is_err());
        let mut empty = Vec::new();
        write_end(&mut empty, 0, 0, 0, b"hi").unwrap();
        let archive = parse(&Source::Memory(&empty)).map_err(|_| ()).unwrap();
        assert_eq!(archive.comment, b"hi");
        empty.push(0);
        assert!(parse(&Source::Memory(&empty)).is_err());
    }

    #[test]
    fn path_rules() {
        assert!(check_path(b"a/b/c.txt").is_ok());
        assert!(check_path(b"a/..b/c").is_ok());
        for bad in [&b"../x"[..], b"/etc/passwd", b"a/../../x", b"C:\\x", b"\\\\server\\x", b"a\\..\\x"] {
            assert!(check_path(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }
}
