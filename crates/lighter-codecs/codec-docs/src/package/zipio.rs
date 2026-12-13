//! ZIP container reading and writing for document packages.
//!
//! The reader trusts nothing: every offset is bounds-checked, entries may not overlap, names are
//! validated (no absolute paths, traversal, drive letters, duplicates), only stored and deflate
//! are accepted, and expansion is bounded both by declared sizes and while inflating. The writer
//! preserves entry order, timestamps, attributes, extra fields and comments, and switches to
//! Zip64 records only where a size, offset or count requires it.

use std::collections::HashSet;
use std::ops::Range;

use lighter_plugin_sdk::CodecError;

use crate::deflate::{self, Framing};
use crate::limits::{
    MAX_ZIP_ENTRIES, MAX_ZIP_ENTRY, MAX_ZIP_RATIO, MAX_ZIP_TOTAL_RATIO, MAX_ZIP_TOTAL_UNCOMPRESSED, ZIP_RATIO_FLOOR,
    ZIP_TOTAL_FLOOR,
};

const LOCAL_SIG: u32 = 0x0403_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EXTRA: u16 = 0x0001;

pub(crate) const STORED: u16 = 0;
pub(crate) const DEFLATED: u16 = 8;

/// One archive member as the central directory describes it.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub name: String,
    pub version_made_by: u16,
    pub flags: u16,
    pub method: u16,
    pub dos_time: u16,
    pub dos_date: u16,
    pub crc32: u32,
    pub size: u64,
    pub internal_attr: u16,
    pub external_attr: u32,
    /// Extra fields without the Zip64 field (regenerated on write).
    pub central_extra: Vec<u8>,
    pub local_extra: Vec<u8>,
    pub comment: Vec<u8>,
    /// Compressed bytes inside the archive buffer.
    pub data: Range<usize>,
}

impl Entry {
    pub(crate) fn is_dir(&self) -> bool {
        self.name.ends_with('/')
    }
}

/// A parsed archive borrowing its bytes.
pub(crate) struct Archive<'a> {
    pub bytes: &'a [u8],
    pub entries: Vec<Entry>,
    pub comment: Vec<u8>,
}

fn corrupt(msg: impl Into<String>) -> CodecError {
    CodecError::Corrupt(msg.into())
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn at(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        let end = self.pos.checked_add(n).ok_or_else(|| corrupt("ZIP offset overflow"))?;
        let s = self.data.get(self.pos..end).ok_or_else(|| corrupt("ZIP structure is truncated"))?;
        self.pos = end;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16, CodecError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, CodecError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, CodecError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes(b.try_into().map_err(|_| corrupt("ZIP structure is truncated"))?))
    }
}

fn to_usize(v: u64) -> Result<usize, CodecError> {
    usize::try_from(v).map_err(|_| corrupt("ZIP offset does not fit in memory"))
}

impl<'a> Archive<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self, CodecError> {
        let eocd = find_eocd(bytes)?;
        let mut c = Cursor::at(bytes, eocd + 4);
        let disk = c.u16()?;
        let cd_disk = c.u16()?;
        let _entries_on_disk = c.u16()?;
        let mut count = u64::from(c.u16()?);
        let mut cd_size = u64::from(c.u32()?);
        let mut cd_offset = u64::from(c.u32()?);
        let comment_len = usize::from(c.u16()?);
        let comment = bytes.get(eocd + 22..eocd + 22 + comment_len).unwrap_or(&bytes[(eocd + 22).min(bytes.len())..]);
        let needs_zip64 = count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF;
        if needs_zip64 || (eocd >= 20 && read_u32(bytes, eocd - 20) == Some(ZIP64_LOCATOR_SIG)) {
            if let Some((n, size, offset)) = read_zip64_eocd(bytes, eocd)? {
                count = n;
                cd_size = size;
                cd_offset = offset;
            } else if needs_zip64 {
                return Err(corrupt("ZIP64 end of central directory is missing"));
            }
        } else if disk != 0 || cd_disk != 0 {
            return Err(CodecError::Unsupported("multi-volume ZIP archives are not supported".into()));
        }
        if count as usize > MAX_ZIP_ENTRIES {
            return Err(CodecError::LimitExceeded(format!(
                "archive lists {count} entries; the limit is {MAX_ZIP_ENTRIES}"
            )));
        }
        let cd_start = to_usize(cd_offset)?;
        let cd_end = cd_start.checked_add(to_usize(cd_size)?).ok_or_else(|| corrupt("central directory overflows"))?;
        if cd_end > bytes.len() {
            return Err(corrupt("central directory lies outside the file"));
        }
        let mut entries = Vec::with_capacity(count as usize);
        let mut c = Cursor::at(bytes, cd_start);
        let mut names = HashSet::new();
        let mut total: u64 = 0;
        let max_total =
            (bytes.len() as u64).saturating_mul(MAX_ZIP_TOTAL_RATIO).clamp(ZIP_TOTAL_FLOOR, MAX_ZIP_TOTAL_UNCOMPRESSED);
        for _ in 0..count {
            if c.pos >= cd_end {
                return Err(corrupt("central directory is shorter than its entry count"));
            }
            let entry = read_central(&mut c, bytes)?;
            if !names.insert(entry.name.to_ascii_lowercase()) {
                return Err(corrupt(format!("duplicate entry name {:?}", entry.name)));
            }
            total = total.saturating_add(entry.size);
            if total > max_total {
                return Err(CodecError::LimitExceeded(format!(
                    "archive expands to more than {} MB (zip bomb protection)",
                    max_total >> 20
                )));
            }
            entries.push(entry);
        }
        check_overlap(&entries)?;
        Ok(Self { bytes, entries, comment: comment.to_vec() })
    }

    pub(crate) fn raw(&self, index: usize) -> &'a [u8] {
        &self.bytes[self.entries[index].data.clone()]
    }

    /// The uncompressed bytes of an entry, verified against its size and CRC.
    pub(crate) fn read(&self, index: usize) -> Result<Vec<u8>, CodecError> {
        let e = &self.entries[index];
        let size = to_usize(e.size)?;
        let raw = self.raw(index);
        let data = match e.method {
            STORED => {
                if raw.len() != size {
                    return Err(corrupt(format!("{}: stored size does not match", e.name)));
                }
                raw.to_vec()
            }
            DEFLATED => match deflate::inflate(raw, Framing::Raw, size) {
                Ok(d) if d.len() == size => d,
                Ok(_) => return Err(corrupt(format!("{}: inflated size does not match the directory", e.name))),
                Err(deflate::InflateError::Limit) => {
                    return Err(CodecError::LimitExceeded(format!("{}: expands beyond its declared size", e.name)));
                }
                Err(deflate::InflateError::Corrupt) => {
                    return Err(corrupt(format!("{}: invalid deflate data", e.name)));
                }
            },
            m => return Err(CodecError::Unsupported(format!("{}: compression method {m}", e.name))),
        };
        if deflate::crc32(&data) != e.crc32 {
            return Err(corrupt(format!("{}: CRC mismatch", e.name)));
        }
        Ok(data)
    }

    pub(crate) fn index_of(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.name.eq_ignore_ascii_case(name))
    }
}

fn read_u32(bytes: &[u8], pos: usize) -> Option<u32> {
    bytes.get(pos..pos + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn find_eocd(bytes: &[u8]) -> Result<usize, CodecError> {
    if bytes.len() < 22 {
        return Err(corrupt("too short to be a ZIP archive"));
    }
    let lowest = bytes.len().saturating_sub(22 + 0xFFFF);
    let mut fallback = None;
    for pos in (lowest..=bytes.len() - 22).rev() {
        if read_u32(bytes, pos) == Some(EOCD_SIG) {
            let comment_len = usize::from(u16::from_le_bytes([bytes[pos + 20], bytes[pos + 21]]));
            if pos + 22 + comment_len == bytes.len() {
                return Ok(pos);
            }
            fallback.get_or_insert(pos);
        }
    }
    fallback.ok_or_else(|| corrupt("end of central directory not found; not a ZIP archive"))
}

fn read_zip64_eocd(bytes: &[u8], eocd: usize) -> Result<Option<(u64, u64, u64)>, CodecError> {
    if eocd < 20 || read_u32(bytes, eocd - 20) != Some(ZIP64_LOCATOR_SIG) {
        return Ok(None);
    }
    // Locator: signature, disk number, record offset, disk count.
    let mut c = Cursor::at(bytes, eocd - 12);
    let record = to_usize(c.u64()?)?;
    let mut r = Cursor::at(bytes, record);
    if r.u32()? != ZIP64_EOCD_SIG {
        return Err(corrupt("ZIP64 end of central directory record is invalid"));
    }
    let _size = r.u64()?;
    let _made_by = r.u16()?;
    let _needed = r.u16()?;
    let disk = r.u32()?;
    let cd_disk = r.u32()?;
    if disk != 0 || cd_disk != 0 {
        return Err(CodecError::Unsupported("multi-volume ZIP archives are not supported".into()));
    }
    let _on_disk = r.u64()?;
    let count = r.u64()?;
    let size = r.u64()?;
    let offset = r.u64()?;
    Ok(Some((count, size, offset)))
}

fn read_central(c: &mut Cursor<'_>, bytes: &[u8]) -> Result<Entry, CodecError> {
    if c.u32()? != CENTRAL_SIG {
        return Err(corrupt("central directory entry signature is invalid"));
    }
    let version_made_by = c.u16()?;
    let _version_needed = c.u16()?;
    let flags = c.u16()?;
    let method = c.u16()?;
    let dos_time = c.u16()?;
    let dos_date = c.u16()?;
    let crc32 = c.u32()?;
    let mut compressed_size = u64::from(c.u32()?);
    let mut size = u64::from(c.u32()?);
    let name_len = usize::from(c.u16()?);
    let extra_len = usize::from(c.u16()?);
    let comment_len = usize::from(c.u16()?);
    let disk = c.u16()?;
    let internal_attr = c.u16()?;
    let external_attr = c.u32()?;
    let mut offset = u64::from(c.u32()?);
    let raw_name = c.take(name_len)?;
    let extra = c.take(extra_len)?;
    let comment = c.take(comment_len)?.to_vec();

    let mut needs = [size == 0xFFFF_FFFF, compressed_size == 0xFFFF_FFFF, offset == 0xFFFF_FFFF, disk == 0xFFFF];
    if let Some(z) = find_extra(extra, ZIP64_EXTRA) {
        let mut zc = Cursor::at(z, 0);
        if needs[0] {
            size = zc.u64()?;
            needs[0] = false;
        }
        if needs[1] {
            compressed_size = zc.u64()?;
            needs[1] = false;
        }
        if needs[2] {
            offset = zc.u64()?;
            needs[2] = false;
        }
        needs[3] = false;
    }
    if needs.iter().any(|&n| n) {
        return Err(corrupt("ZIP64 sizes are missing for a large entry"));
    }

    let name = validate_name(raw_name, flags)?;
    if flags & 0x0001 != 0 || flags & 0x0040 != 0 {
        return Err(CodecError::Unsupported(format!(
            "the document is password-protected ({name} is encrypted); remove the password first"
        )));
    }
    if method != STORED && method != DEFLATED {
        return Err(CodecError::Unsupported(format!(
            "{name} uses ZIP compression method {method}; only stored and deflate are read"
        )));
    }
    if size > MAX_ZIP_ENTRY {
        return Err(CodecError::LimitExceeded(format!("{name} expands to {size} bytes")));
    }
    if size > ZIP_RATIO_FLOOR && size / compressed_size.max(1) > MAX_ZIP_RATIO {
        return Err(CodecError::LimitExceeded(format!(
            "{name} expands {}:1, which only a zip bomb does",
            size / compressed_size.max(1)
        )));
    }

    let local = to_usize(offset)?;
    let mut l = Cursor::at(bytes, local);
    if l.u32()? != LOCAL_SIG {
        return Err(corrupt(format!("{name}: local header signature is invalid")));
    }
    let _ = l.take(22)?;
    let local_name_len = usize::from(l.u16()?);
    let local_extra_len = usize::from(l.u16()?);
    let _ = l.take(local_name_len)?;
    let local_extra = l.take(local_extra_len)?;
    let start = l.pos;
    let end = start.checked_add(to_usize(compressed_size)?).ok_or_else(|| corrupt("entry size overflows"))?;
    if end > bytes.len() {
        return Err(corrupt(format!("{name}: data runs past the end of the file")));
    }
    Ok(Entry {
        name,
        version_made_by,
        flags,
        method,
        dos_time,
        dos_date,
        crc32,
        size,
        internal_attr,
        external_attr,
        central_extra: without_extra(extra, ZIP64_EXTRA),
        local_extra: without_extra(local_extra, ZIP64_EXTRA),
        comment,
        data: start..end,
    })
}

fn validate_name(raw: &[u8], flags: u16) -> Result<String, CodecError> {
    let name = if flags & 0x0800 != 0 || raw.is_ascii() {
        String::from_utf8(raw.to_vec()).map_err(|_| corrupt("entry name is not valid UTF-8"))?
    } else {
        raw.iter().map(|&b| cp437(b)).collect()
    };
    let bad = |why: &str| corrupt(format!("unsafe entry name {name:?}: {why}"));
    if name.is_empty() {
        return Err(bad("empty"));
    }
    if name.contains('\0') {
        return Err(bad("contains NUL"));
    }
    if name.contains('\\') {
        return Err(bad("contains a backslash"));
    }
    if name.starts_with('/') {
        return Err(bad("absolute path"));
    }
    let b = name.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return Err(bad("drive letter"));
    }
    let trimmed = name.strip_suffix('/').unwrap_or(&name);
    if trimmed.split('/').any(|c| c == ".." || c == "." || c.is_empty()) {
        return Err(bad("path traversal or empty component"));
    }
    Ok(name)
}

/// IBM code page 437, the legacy ZIP name encoding (only the printable upper half matters).
fn cp437(b: u8) -> char {
    const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
    if b < 0x80 { char::from(b) } else { HIGH.chars().nth(usize::from(b - 0x80)).unwrap_or('?') }
}

fn find_extra(extra: &[u8], id: u16) -> Option<&[u8]> {
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]));
        let body = extra.get(pos + 4..pos + 4 + len)?;
        if tag == id {
            return Some(body);
        }
        pos += 4 + len;
    }
    None
}

/// Extra fields minus `id`; a malformed tail is dropped rather than copied.
fn without_extra(extra: &[u8], id: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(extra.len());
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]));
        let Some(field) = extra.get(pos..pos + 4 + len) else { break };
        if tag != id {
            out.extend_from_slice(field);
        }
        pos += 4 + len;
    }
    out
}

/// Overlapping members are how "quine" zip bombs multiply their expansion.
fn check_overlap(entries: &[Entry]) -> Result<(), CodecError> {
    let mut ranges: Vec<Range<usize>> = entries.iter().map(|e| e.data.clone()).collect();
    ranges.sort_by_key(|r| r.start);
    for pair in ranges.windows(2) {
        if pair[1].start < pair[0].end {
            return Err(CodecError::LimitExceeded("archive members overlap (zip bomb construction)".into()));
        }
    }
    Ok(())
}

/// How an entry's bytes are stored in the output.
pub(crate) struct Payload<'b> {
    pub method: u16,
    pub crc32: u32,
    pub size: u64,
    pub compressed: &'b [u8],
}

/// Streams entries into a new archive.
pub(crate) struct Writer {
    out: Vec<u8>,
    central: Vec<u8>,
    count: u64,
}

impl Writer {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { out: Vec::with_capacity(capacity), central: Vec::new(), count: 0 }
    }

    /// Appends `entry`'s metadata with new data. `bare` drops extra fields (the ODF/EPUB
    /// `mimetype` entry must have none).
    pub(crate) fn add(&mut self, entry: &Entry, payload: &Payload<'_>, bare: bool) {
        let offset = self.out.len() as u64;
        let csize = payload.compressed.len() as u64;
        let zip64_sizes = payload.size >= 0xFFFF_FFFF || csize >= 0xFFFF_FFFF;
        let zip64_offset = offset >= 0xFFFF_FFFF;
        let needed: u16 = if zip64_sizes || zip64_offset {
            45
        } else if payload.method == DEFLATED || entry.is_dir() {
            20
        } else {
            10
        };
        // Sizes now precede the data, so no data descriptor; deflate option bits are cleared.
        // Names are written as UTF-8, which bit 11 must announce when they are not ASCII.
        let mut flags = entry.flags & !(0x0008 | 0x0006);
        if !entry.name.is_ascii() {
            flags |= 0x0800;
        }
        let (local_extra, central_extra): (&[u8], &[u8]) =
            if bare { (&[], &[]) } else { (&entry.local_extra, &entry.central_extra) };

        let mut local_zip64 = Vec::new();
        if zip64_sizes {
            local_zip64.extend_from_slice(&ZIP64_EXTRA.to_le_bytes());
            local_zip64.extend_from_slice(&16u16.to_le_bytes());
            local_zip64.extend_from_slice(&payload.size.to_le_bytes());
            local_zip64.extend_from_slice(&csize.to_le_bytes());
        }
        let name = entry.name.as_bytes();
        let out = &mut self.out;
        out.extend_from_slice(&LOCAL_SIG.to_le_bytes());
        out.extend_from_slice(&needed.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&payload.method.to_le_bytes());
        out.extend_from_slice(&entry.dos_time.to_le_bytes());
        out.extend_from_slice(&entry.dos_date.to_le_bytes());
        out.extend_from_slice(&payload.crc32.to_le_bytes());
        out.extend_from_slice(&(if zip64_sizes { 0xFFFF_FFFF } else { csize as u32 }).to_le_bytes());
        out.extend_from_slice(&(if zip64_sizes { 0xFFFF_FFFF } else { payload.size as u32 }).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&((local_extra.len() + local_zip64.len()) as u16).to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&local_zip64);
        out.extend_from_slice(local_extra);
        out.extend_from_slice(payload.compressed);

        let mut central_zip64 = Vec::new();
        if zip64_sizes || zip64_offset {
            let mut body = Vec::new();
            if zip64_sizes {
                body.extend_from_slice(&payload.size.to_le_bytes());
                body.extend_from_slice(&csize.to_le_bytes());
            }
            if zip64_offset {
                body.extend_from_slice(&offset.to_le_bytes());
            }
            central_zip64.extend_from_slice(&ZIP64_EXTRA.to_le_bytes());
            central_zip64.extend_from_slice(&(body.len() as u16).to_le_bytes());
            central_zip64.extend_from_slice(&body);
        }
        let c = &mut self.central;
        c.extend_from_slice(&CENTRAL_SIG.to_le_bytes());
        c.extend_from_slice(&entry.version_made_by.to_le_bytes());
        c.extend_from_slice(&needed.to_le_bytes());
        c.extend_from_slice(&flags.to_le_bytes());
        c.extend_from_slice(&payload.method.to_le_bytes());
        c.extend_from_slice(&entry.dos_time.to_le_bytes());
        c.extend_from_slice(&entry.dos_date.to_le_bytes());
        c.extend_from_slice(&payload.crc32.to_le_bytes());
        c.extend_from_slice(&(if zip64_sizes { 0xFFFF_FFFF } else { csize as u32 }).to_le_bytes());
        c.extend_from_slice(&(if zip64_sizes { 0xFFFF_FFFF } else { payload.size as u32 }).to_le_bytes());
        c.extend_from_slice(&(name.len() as u16).to_le_bytes());
        c.extend_from_slice(&((central_extra.len() + central_zip64.len()) as u16).to_le_bytes());
        c.extend_from_slice(&(if bare { 0u16 } else { entry.comment.len() as u16 }).to_le_bytes());
        c.extend_from_slice(&0u16.to_le_bytes());
        c.extend_from_slice(&entry.internal_attr.to_le_bytes());
        c.extend_from_slice(&entry.external_attr.to_le_bytes());
        c.extend_from_slice(&(if zip64_offset { 0xFFFF_FFFF } else { offset as u32 }).to_le_bytes());
        c.extend_from_slice(name);
        c.extend_from_slice(&central_zip64);
        c.extend_from_slice(central_extra);
        if !bare {
            c.extend_from_slice(&entry.comment);
        }
        self.count += 1;
    }

    pub(crate) fn finish(mut self, comment: &[u8]) -> Vec<u8> {
        let cd_offset = self.out.len() as u64;
        let cd_size = self.central.len() as u64;
        self.out.extend_from_slice(&self.central);
        let zip64 = self.count >= 0xFFFF || cd_offset >= 0xFFFF_FFFF || cd_size >= 0xFFFF_FFFF;
        if zip64 {
            let record = self.out.len() as u64;
            let o = &mut self.out;
            o.extend_from_slice(&ZIP64_EOCD_SIG.to_le_bytes());
            o.extend_from_slice(&44u64.to_le_bytes());
            o.extend_from_slice(&45u16.to_le_bytes());
            o.extend_from_slice(&45u16.to_le_bytes());
            o.extend_from_slice(&0u32.to_le_bytes());
            o.extend_from_slice(&0u32.to_le_bytes());
            o.extend_from_slice(&self.count.to_le_bytes());
            o.extend_from_slice(&self.count.to_le_bytes());
            o.extend_from_slice(&cd_size.to_le_bytes());
            o.extend_from_slice(&cd_offset.to_le_bytes());
            o.extend_from_slice(&ZIP64_LOCATOR_SIG.to_le_bytes());
            o.extend_from_slice(&0u32.to_le_bytes());
            o.extend_from_slice(&record.to_le_bytes());
            o.extend_from_slice(&1u32.to_le_bytes());
        }
        let count16 = if zip64 { 0xFFFF } else { self.count as u16 };
        let comment = &comment[..comment.len().min(0xFFFF)];
        let o = &mut self.out;
        o.extend_from_slice(&EOCD_SIG.to_le_bytes());
        o.extend_from_slice(&0u16.to_le_bytes());
        o.extend_from_slice(&0u16.to_le_bytes());
        o.extend_from_slice(&count16.to_le_bytes());
        o.extend_from_slice(&count16.to_le_bytes());
        o.extend_from_slice(&(if zip64 { 0xFFFF_FFFF } else { cd_size as u32 }).to_le_bytes());
        o.extend_from_slice(&(if zip64 { 0xFFFF_FFFF } else { cd_offset as u32 }).to_le_bytes());
        o.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        o.extend_from_slice(comment);
        self.out
    }
}

/// Builds a new package from `(name, data, deflate)` with fixed timestamps.
pub(crate) fn build(entries: &[(&str, &[u8], bool)], comment: &[u8]) -> Vec<u8> {
    let mut w = Writer::new(1024);
    for (name, data, compress) in entries {
        let (method, compressed) =
            if *compress { (DEFLATED, deflate::zlib_rs(data, Framing::Raw, 6)) } else { (STORED, data.to_vec()) };
        let entry = Entry {
            name: (*name).to_owned(),
            version_made_by: 20,
            flags: 0x0800,
            method,
            dos_time: 0x6000,
            dos_date: 0x5821,
            crc32: 0,
            size: 0,
            internal_attr: 0,
            external_attr: 0,
            central_extra: Vec::new(),
            local_extra: Vec::new(),
            comment: Vec::new(),
            data: 0..0,
        };
        w.add(
            &entry,
            &Payload { method, crc32: deflate::crc32(data), size: data.len() as u64, compressed: &compressed },
            false,
        );
    }
    w.finish(comment)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn build(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        super::build(entries, b"archive comment")
    }

    #[test]
    fn roundtrip() {
        let big: Vec<u8> = (0..100_000u32).map(|i| (i % 97) as u8).collect();
        let zip = build(&[("mimetype", b"application/epub+zip", false), ("a/b.xml", &big, true), ("dir/", b"", false)]);
        let a = Archive::parse(&zip).unwrap();
        assert_eq!(a.entries.len(), 3);
        assert_eq!(a.comment, b"archive comment");
        assert_eq!(a.read(0).unwrap(), b"application/epub+zip");
        assert_eq!(a.read(1).unwrap(), big);
        assert!(a.entries[2].is_dir());
        assert_eq!(a.entries[1].dos_date, 0x5821);
        assert_eq!(a.index_of("A/B.XML"), Some(1));
    }

    #[test]
    fn rejects_unsafe_names() {
        for name in ["../evil.txt", "/abs.txt", "C:/x.txt", "a/../../b", "a\\b", "a//b", "./x"] {
            let zip = build(&[(name, b"x", false)]);
            let err = Archive::parse(&zip).err().unwrap_or_else(|| panic!("{name} accepted"));
            assert_eq!(err.kind(), "Corrupt", "{name}: {err}");
        }
        let zip = build(&[("a.xml", b"1", false), ("A.XML", b"2", false)]);
        assert!(Archive::parse(&zip).err().unwrap().message().contains("duplicate"));
    }

    #[test]
    fn rejects_bombs() {
        let zeros = vec![0u8; 80_000_000];
        let zip = build(&[("bomb.xml", &zeros, true)]);
        assert!(zip.len() < 100_000);
        let err = Archive::parse(&zip).err().unwrap();
        assert_eq!(err.kind(), "LimitExceeded", "{err}");

        // Highly repetitive but modest XML reaches deflate's ratio limit legitimately.
        let repetitive = build(&[("sheet.xml", &vec![b'a'; 4_000_000], true)]);
        assert_eq!(Archive::parse(&repetitive).unwrap().read(0).unwrap().len(), 4_000_000);

        // A member whose real expansion exceeds its declared size.
        let mut seed = 7u32;
        let text: Vec<u8> = (0..400_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                b'a' + (seed >> 16) as u8 % 26
            })
            .collect();
        let mut zip = build(&[("lie.xml", &text, true)]);
        let a = Archive::parse(&zip).unwrap();
        let central = a.entries[0].data.end;
        let cd = central + crate::sniff::memfind(&zip[central..], &CENTRAL_SIG.to_le_bytes()).unwrap();
        zip[cd + 24..cd + 28].copy_from_slice(&1000u32.to_le_bytes());
        let a = Archive::parse(&zip).unwrap();
        assert_eq!(a.read(0).unwrap_err().kind(), "LimitExceeded");

        // Many members each below the per-member check still add up to a bomb.
        let small: Vec<(String, Vec<u8>)> = (0..20).map(|i| (format!("part{i}.xml"), vec![b'x'; 1000])).collect();
        let refs: Vec<(&str, &[u8], bool)> = small.iter().map(|(n, d)| (n.as_str(), d.as_slice(), true)).collect();
        let mut zip = build(&refs);
        let a = Archive::parse(&zip).unwrap();
        let mut pos = a.entries.last().unwrap().data.end;
        while let Some(i) = crate::sniff::memfind(&zip[pos..], &CENTRAL_SIG.to_le_bytes()) {
            let cd = pos + i;
            zip[cd + 24..cd + 28].copy_from_slice(&(60u32 << 20).to_le_bytes());
            pos = cd + 4;
        }
        let err = Archive::parse(&zip).err().unwrap();
        assert_eq!(err.kind(), "LimitExceeded", "{err}");
    }

    #[test]
    fn rejects_garbage_and_truncation() {
        assert!(Archive::parse(b"").is_err());
        assert!(Archive::parse(b"PK\x03\x04 this is not a zip at all, really not").is_err());
        let zip = build(&[("a.txt", b"hello world", true)]);
        for cut in [10, zip.len() / 2, zip.len() - 1] {
            let _ = Archive::parse(&zip[..cut]);
        }
        let mut flipped = zip.clone();
        let a = Archive::parse(&zip).unwrap();
        let first = a.entries[0].data.start;
        flipped[first] ^= 0xFF;
        if let Ok(a) = Archive::parse(&flipped) {
            assert!(a.read(0).is_err());
        }
    }

    #[test]
    fn zip64_writer_records_are_readable() {
        let mut w = Writer::new(0);
        let entry = Entry {
            name: "x".into(),
            version_made_by: 20,
            flags: 0,
            method: STORED,
            dos_time: 0,
            dos_date: 0x21,
            crc32: 0,
            size: 0,
            internal_attr: 0,
            external_attr: 0,
            central_extra: Vec::new(),
            local_extra: Vec::new(),
            comment: Vec::new(),
            data: 0..0,
        };
        for i in 0..70_000u32 {
            let mut e = entry.clone();
            e.name = format!("f{i}");
            w.add(&e, &Payload { method: STORED, crc32: 0, size: 0, compressed: &[] }, false);
        }
        let zip = w.finish(b"");
        let a = Archive::parse(&zip).unwrap();
        assert_eq!(a.entries.len(), 70_000);
        assert_eq!(a.entries[69_999].name, "f69999");
    }
}
