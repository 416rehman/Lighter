//! WOFF2 (W3C Recommendation): one Brotli stream of optionally transformed tables. Pure-Rust
//! encoder and decoder; the decoder follows the reference implementation's validation rules.

use std::io::{self, Read};

use brotli::enc::BrotliEncoderParams;
use brotli::enc::backward_references::BrotliEncoderMode;
use lighter_plugin_sdk::{CodecError, ProgressSink};

use super::glyf;
use super::sfnt::{self, Font, Table, Tag, be16, be32};
use super::woff::Extras;
use crate::common::{check_cancelled, corrupt, from_io, limit};

pub(crate) const SIGNATURE: &[u8; 4] = b"wOF2";
const HEADER: usize = 48;
const MAX_METADATA: usize = 16 << 20;

const KNOWN_TAGS: [&Tag; 63] = [
    b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm", b"glyf", b"loca",
    b"prep", b"CFF ", b"VORG", b"EBDT", b"EBLC", b"gasp", b"hdmx", b"kern", b"LTSH", b"PCLT", b"VDMX", b"vhea",
    b"vmtx", b"BASE", b"GDEF", b"GPOS", b"GSUB", b"EBSC", b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL",
    b"SVG ", b"sbix", b"acnt", b"avar", b"bdat", b"bloc", b"bsln", b"cvar", b"fdsc", b"feat", b"fmtx", b"fvar",
    b"gvar", b"hsty", b"just", b"lcar", b"mort", b"morx", b"opbd", b"prop", b"trak", b"Zapf", b"Silf", b"Glat",
    b"Gloc", b"Feat", b"Sill",
];

/// Version bits for the null transform of glyf/loca, and for the hmtx transform.
const GLYF_NULL: u8 = 3;
const HMTX_TRANSFORMED: u8 = 1;

fn read_base128(data: &[u8], at: &mut usize) -> Option<u32> {
    let mut value = 0u32;
    for i in 0..5 {
        let byte = *data.get(*at)?;
        *at += 1;
        if (i == 0 && byte == 0x80) || value & 0xFE00_0000 != 0 {
            return None;
        }
        value = value << 7 | u32::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn write_base128(out: &mut Vec<u8>, value: u32) {
    let groups = (32 - value.leading_zeros()).div_ceil(7).max(1);
    for i in (0..groups).rev() {
        let byte = (value >> (7 * i)) as u8 & 0x7F;
        out.push(if i == 0 { byte } else { byte | 0x80 });
    }
}

/// Feeds Brotli in slices so a cancelled job stops at the next slice.
struct Cancellable<'a> {
    data: &'a [u8],
    sink: &'a dyn ProgressSink,
}

impl Read for Cancellable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.sink.is_cancelled() {
            return Err(crate::common::to_io(CodecError::Cancelled));
        }
        self.data.read(buf)
    }
}

pub(crate) fn brotli_compress(
    data: &[u8],
    mode: BrotliEncoderMode,
    sink: &dyn ProgressSink,
) -> Result<Vec<u8>, CodecError> {
    let params = BrotliEncoderParams {
        quality: 11,
        mode,
        size_hint: data.len(),
        lgwin: (usize::BITS - (data.len() + 16).leading_zeros()).clamp(10, 24) as i32,
        ..BrotliEncoderParams::default()
    };
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    brotli::enc::BrotliCompress(&mut Cancellable { data, sink }, &mut out, &params).map_err(from_io)?;
    Ok(out)
}

pub(crate) fn brotli_decompress(data: &[u8], expected: usize, what: &str) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(expected.min(16 << 20));
    brotli::Decompressor::new(data, 64 << 10)
        .take(expected as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| corrupt(format!("{what} is not valid Brotli data ({e})")))?;
    if out.len() != expected {
        return Err(corrupt(format!("{what} decompresses to {} bytes instead of {expected}", out.len())));
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    tag: Tag,
    version: u8,
    orig_length: u32,
    /// Bytes in the decompressed stream.
    stored: u32,
}

impl Entry {
    fn transformed(&self) -> bool {
        match &self.tag {
            b"glyf" | b"loca" => self.version != GLYF_NULL,
            _ => self.version != 0,
        }
    }
}

/// A decoded WOFF2: the font plus what is needed to recompress it without re-encoding.
pub(crate) struct Decoded {
    pub(crate) font: Font,
    pub(crate) extras: Extras,
    total_sfnt: u32,
    /// Header-independent directory bytes and the decompressed table stream, kept verbatim.
    directory: Vec<u8>,
    stream: Vec<u8>,
    metadata_compressed: Option<Vec<u8>>,
}

pub(crate) fn decode(data: &[u8]) -> Result<Decoded, CodecError> {
    let short = || corrupt("WOFF2 header is truncated");
    if data.len() < HEADER || &data[..4] != SIGNATURE {
        return Err(corrupt("not a WOFF2 font"));
    }
    let field = |at| be32(data, at).ok_or_else(short);
    let flavor = field(4)?;
    if flavor == sfnt::COLLECTION {
        return Err(CodecError::Unsupported("WOFF2 font collections are not optimized".into()));
    }
    sfnt::check_flavor(flavor)?;
    if field(8)? as usize != data.len() {
        return Err(corrupt("WOFF2 length field does not match the file size (truncated download?)"));
    }
    let count = usize::from(be16(data, 12).ok_or_else(short)?);
    if count == 0 || count > sfnt::MAX_TABLES {
        return Err(corrupt("WOFF2 font has no tables or an implausible number of them"));
    }
    let total_sfnt = field(16)?;
    let compressed_length = field(20)? as usize;
    let version = [be16(data, 24).ok_or_else(short)?, be16(data, 26).ok_or_else(short)?];
    let (meta_offset, meta_length, meta_orig) = (field(28)? as usize, field(32)? as usize, field(36)? as usize);
    let (priv_offset, priv_length) = (field(40)? as usize, field(44)? as usize);

    let mut at = HEADER;
    let mut entries = Vec::with_capacity(count);
    let mut stream_len = 0u64;
    let bad_directory = || corrupt("WOFF2 table directory is malformed");
    for _ in 0..count {
        let flags = *data.get(at).ok_or_else(bad_directory)?;
        at += 1;
        let tag: Tag = if flags & 0x3F == 0x3F {
            let tag = data.get(at..at + 4).ok_or_else(bad_directory)?;
            at += 4;
            [tag[0], tag[1], tag[2], tag[3]]
        } else {
            *KNOWN_TAGS[usize::from(flags & 0x3F)]
        };
        let version = flags >> 6;
        let orig_length = read_base128(data, &mut at).ok_or_else(bad_directory)?;
        let mut entry = Entry { tag, version, orig_length, stored: orig_length };
        let transformed = match &tag {
            b"glyf" | b"loca" => version == 0,
            b"hmtx" => match version {
                0 => false,
                HMTX_TRANSFORMED => true,
                _ => return Err(corrupt("WOFF2 hmtx uses an unknown transform")),
            },
            _ if version != 0 => return Err(corrupt("WOFF2 table uses an unknown transform")),
            _ => false,
        };
        if matches!(&tag, b"glyf" | b"loca") && !matches!(version, 0 | GLYF_NULL) {
            return Err(corrupt("WOFF2 glyf/loca use an unknown transform"));
        }
        if transformed {
            entry.stored = read_base128(data, &mut at).ok_or_else(bad_directory)?;
            if &tag == b"loca" && entry.stored != 0 {
                return Err(corrupt("WOFF2 transformed loca must be empty"));
            }
        }
        stream_len += u64::from(entry.stored);
        entries.push(entry);
    }
    sfnt::check_unique(entries.iter().map(|e| e.tag))?;
    if stream_len > sfnt::MAX_FONT as u64 {
        return Err(limit(format!("WOFF2 font expands beyond {} MiB", sfnt::MAX_FONT >> 20)));
    }
    let directory = data[HEADER..at].to_vec();
    let compressed = data
        .get(at..at.saturating_add(compressed_length))
        .ok_or_else(|| corrupt("WOFF2 compressed data runs past the end of the file"))?;
    let stream = brotli_decompress(compressed, stream_len as usize, "WOFF2 font data")?;

    let mut next = (at + compressed_length).div_ceil(4) * 4;
    let mut metadata = None;
    let mut metadata_compressed = None;
    if meta_offset != 0 && meta_length != 0 {
        if meta_offset != next || meta_offset + meta_length > data.len() {
            return Err(corrupt("WOFF2 metadata block is misplaced"));
        }
        if meta_orig > MAX_METADATA {
            return Err(limit("WOFF2 metadata block is larger than 16 MiB"));
        }
        let raw = &data[meta_offset..meta_offset + meta_length];
        metadata = Some(brotli_decompress(raw, meta_orig, "WOFF2 metadata")?);
        metadata_compressed = Some(raw.to_vec());
        next = (meta_offset + meta_length).div_ceil(4) * 4;
    }
    let mut private = None;
    if priv_offset != 0 && priv_length != 0 {
        if priv_offset != next || priv_offset + priv_length > data.len() {
            return Err(corrupt("WOFF2 private data block is misplaced"));
        }
        private = Some(data[priv_offset..priv_offset + priv_length].to_vec());
    }

    let font = reconstruct(flavor, &entries, &stream)?;
    Ok(Decoded {
        font,
        extras: Extras { metadata, private, version },
        total_sfnt,
        directory,
        stream,
        metadata_compressed,
    })
}

fn reconstruct(flavor: u32, entries: &[Entry], stream: &[u8]) -> Result<Font, CodecError> {
    let find = |tag: &Tag| entries.iter().find(|e| &e.tag == tag);
    let (glyf_entry, loca_entry) = (find(b"glyf"), find(b"loca"));
    if glyf_entry.is_some() != loca_entry.is_some()
        || glyf_entry.zip(loca_entry).is_some_and(|(g, l)| g.transformed() != l.transformed())
    {
        return Err(corrupt("WOFF2 glyf and loca must be present and transformed together"));
    }
    let mut slices = Vec::with_capacity(entries.len());
    let mut at = 0usize;
    for entry in entries {
        let end = at + entry.stored as usize;
        slices.push(&stream[at..end]);
        at = end;
    }
    let mut glyf_rebuilt = None;
    if let Some(index) = entries.iter().position(|e| &e.tag == b"glyf" && e.transformed()) {
        let rebuilt = glyf::reconstruct(slices[index], sfnt::MAX_FONT)?;
        let expected = (rebuilt.x_mins.len() + 1) * if rebuilt.long_loca { 4 } else { 2 };
        if loca_entry.is_some_and(|l| l.orig_length as usize != expected) {
            return Err(corrupt("WOFF2 loca length does not match the glyph count"));
        }
        glyf_rebuilt = Some(rebuilt);
    }
    let mut tables = Vec::with_capacity(entries.len());
    for (entry, slice) in entries.iter().zip(&slices) {
        let data = match (&entry.tag, entry.transformed()) {
            (_, false) => {
                if entry.stored != entry.orig_length {
                    return Err(corrupt("WOFF2 table length mismatch"));
                }
                slice.to_vec()
            }
            (b"glyf", true) => glyf_rebuilt.as_ref().map(|r| r.glyf.clone()).unwrap_or_default(),
            (b"loca", true) => glyf_rebuilt.as_ref().map(|r| r.loca.clone()).unwrap_or_default(),
            (b"hmtx", true) => {
                let rebuilt =
                    glyf_rebuilt.as_ref().ok_or_else(|| corrupt("WOFF2 hmtx is transformed but glyf is not"))?;
                let hhea_index = entries.iter().position(|e| &e.tag == b"hhea");
                let hhea = hhea_index.map(|i| slices[i]).ok_or_else(|| corrupt("WOFF2 font lacks hhea"))?;
                let num_hmetrics = usize::from(be16(hhea, 34).ok_or_else(|| corrupt("WOFF2 hhea is truncated"))?);
                let hmtx = glyf::reconstruct_hmtx(slice, num_hmetrics, &rebuilt.x_mins)?;
                if hmtx.len() != entry.orig_length as usize {
                    return Err(corrupt("WOFF2 hmtx length does not match its directory entry"));
                }
                hmtx
            }
            _ => return Err(corrupt("WOFF2 table uses an unknown transform")),
        };
        tables.push(Table { tag: entry.tag, data });
    }
    Ok(Font { flavor, tables })
}

/// Directory order of the reference encoder: by tag, with loca right after glyf.
fn table_order(font: &Font) -> Vec<usize> {
    let mut order: Vec<usize> = (0..font.tables.len()).collect();
    order.sort_by_key(|&i| font.tables[i].tag);
    if let (Some(g), Some(l)) = (
        order.iter().position(|&i| &font.tables[i].tag == b"glyf"),
        order.iter().position(|&i| &font.tables[i].tag == b"loca"),
    ) {
        let loca = order.remove(l);
        let glyf_at = if l < g { g - 1 } else { g };
        order.insert(glyf_at + 1, loca);
    }
    order
}

struct Planned<'a> {
    tag: Tag,
    version: u8,
    orig_length: usize,
    data: std::borrow::Cow<'a, [u8]>,
    transformed: bool,
    /// Length of this table in the SFNT a decoder rebuilds.
    rebuilt_length: usize,
}

/// Transformed glyf/loca/hmtx when the font allows it.
struct Transforms {
    glyf: Vec<u8>,
    glyf_rebuilt: usize,
    loca_rebuilt: usize,
    hmtx: Option<Vec<u8>>,
    /// head as stored: transform flag set, and the loca format the decoder will write.
    head: Vec<u8>,
}

fn transforms(font: &Font) -> Option<Transforms> {
    let mut head = font.table(b"head")?.to_vec();
    let long_loca = match be16(&head, 50)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let num_glyphs = usize::from(be16(font.table(b"maxp")?, 4)?);
    let glyphs = glyf::parse_glyphs(font.table(b"glyf")?, font.table(b"loca")?, num_glyphs, long_loca).ok()?;
    // Decoders pad glyphs to 4 bytes, which can outgrow short offsets; switch to long ones then.
    let (glyf, glyf_rebuilt, long_loca) = match glyf::transform(&glyphs, long_loca) {
        Ok((data, rebuilt)) => (data, rebuilt, long_loca),
        Err(_) if !long_loca => {
            let (data, rebuilt) = glyf::transform(&glyphs, true).ok()?;
            (data, rebuilt, true)
        }
        Err(_) => return None,
    };
    head[50..52].copy_from_slice(&u16::from(long_loca).to_be_bytes());
    sfnt::set_transform_flag(&mut head);
    let hmtx = font.table(b"hmtx").zip(font.table(b"hhea")).and_then(|(hmtx, hhea)| {
        let x_mins: Vec<i16> = glyphs.iter().map(glyf::Glyph::x_min).collect();
        glyf::transform_hmtx(hmtx, usize::from(be16(hhea, 34)?), &x_mins)
    });
    let loca_rebuilt = (num_glyphs + 1) * if long_loca { 4 } else { 2 };
    Some(Transforms { glyf, glyf_rebuilt, loca_rebuilt, hmtx, head })
}

/// WOFF2 header fields that do not depend on where the blocks land.
struct Header {
    flavor: u32,
    version: [u16; 2],
    total_sfnt: usize,
    num_tables: usize,
}

fn assemble(
    fixed: Header,
    directory: &[u8],
    compressed: &[u8],
    metadata: Option<(&[u8], usize)>,
    private: Option<&[u8]>,
) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(HEADER + directory.len() + compressed.len() + 8);
    out.resize(HEADER, 0);
    out.extend_from_slice(directory);
    out.extend_from_slice(compressed);
    out.resize(out.len().div_ceil(4) * 4, 0);
    let mut fields = [0u32; 5];
    if let Some((packed, orig)) = metadata {
        fields[..3].copy_from_slice(&[out.len() as u32, packed.len() as u32, orig as u32]);
        out.extend_from_slice(packed);
    }
    if let Some(bytes) = private {
        out.resize(out.len().div_ceil(4) * 4, 0);
        fields[3..].copy_from_slice(&[out.len() as u32, bytes.len() as u32]);
        out.extend_from_slice(bytes);
    }
    let length = u32::try_from(out.len()).map_err(|_| limit("WOFF2 output exceeds 4 GiB"))?;
    let header = &mut out[..HEADER];
    header[..4].copy_from_slice(SIGNATURE);
    header[4..8].copy_from_slice(&fixed.flavor.to_be_bytes());
    header[8..12].copy_from_slice(&length.to_be_bytes());
    header[12..14].copy_from_slice(&(fixed.num_tables as u16).to_be_bytes());
    header[16..20].copy_from_slice(&u32::try_from(fixed.total_sfnt).unwrap_or(u32::MAX).to_be_bytes());
    header[20..24].copy_from_slice(&(compressed.len() as u32).to_be_bytes());
    header[24..26].copy_from_slice(&fixed.version[0].to_be_bytes());
    header[26..28].copy_from_slice(&fixed.version[1].to_be_bytes());
    for (j, value) in fields.into_iter().enumerate() {
        header[28 + 4 * j..32 + 4 * j].copy_from_slice(&value.to_be_bytes());
    }
    Ok(out)
}

/// Metadata compressed for WOFF2, reusing the existing stream when it is already smaller.
fn metadata_block(
    extras: &Extras,
    existing: Option<&[u8]>,
    sink: &dyn ProgressSink,
) -> Result<Option<(Vec<u8>, usize)>, CodecError> {
    let Some(xml) = &extras.metadata else { return Ok(None) };
    let packed = brotli_compress(xml, BrotliEncoderMode::BROTLI_MODE_TEXT, sink)?;
    let best = match existing {
        Some(old) if old.len() <= packed.len() => old.to_vec(),
        _ => packed,
    };
    Ok(Some((best, xml.len())))
}

/// Encodes a font. `transform` enables the glyf/loca and hmtx transforms (falling back to the
/// null transform when the outlines cannot be represented).
pub(crate) fn encode(
    font: &Font,
    extras: &Extras,
    transform: bool,
    sink: &dyn ProgressSink,
) -> Result<Vec<u8>, CodecError> {
    if font.flavor == sfnt::COLLECTION {
        return Err(CodecError::Unsupported("font collections are not optimized".into()));
    }
    let transformed = if transform && font.is_truetype() { transforms(font) } else { None };
    let mut planned = Vec::with_capacity(font.tables.len());
    for index in table_order(font) {
        let table = &font.tables[index];
        let len = table.data.len();
        let bytes = match (&table.tag, &transformed) {
            (b"head", Some(t)) => t.head.as_slice(),
            _ => table.data.as_slice(),
        };
        let plain = Planned {
            tag: table.tag,
            version: if matches!(&table.tag, b"glyf" | b"loca") { GLYF_NULL } else { 0 },
            orig_length: len,
            data: bytes.into(),
            transformed: false,
            rebuilt_length: len,
        };
        let entry = match (&table.tag, &transformed) {
            (b"glyf", Some(t)) => Planned {
                version: 0,
                data: t.glyf.as_slice().into(),
                transformed: true,
                rebuilt_length: t.glyf_rebuilt,
                ..plain
            },
            (b"loca", Some(t)) => Planned {
                version: 0,
                orig_length: t.loca_rebuilt,
                data: Vec::new().into(),
                transformed: true,
                rebuilt_length: t.loca_rebuilt,
                ..plain
            },
            (b"hmtx", Some(Transforms { hmtx: Some(hmtx), .. })) => {
                Planned { version: HMTX_TRANSFORMED, data: hmtx.as_slice().into(), transformed: true, ..plain }
            }
            _ => plain,
        };
        planned.push(entry);
    }

    let mut directory = Vec::with_capacity(planned.len() * 6);
    let mut stream = Vec::with_capacity(planned.iter().map(|p| p.data.len()).sum());
    for p in &planned {
        let index = KNOWN_TAGS.iter().position(|t| **t == p.tag);
        directory.push(index.map_or(0x3F, |i| i as u8) | p.version << 6);
        if index.is_none() {
            directory.extend_from_slice(&p.tag);
        }
        let orig = u32::try_from(p.orig_length).map_err(|_| limit("font table exceeds 4 GiB"))?;
        write_base128(&mut directory, orig);
        if p.transformed {
            write_base128(&mut directory, p.data.len() as u32);
        }
        stream.extend_from_slice(&p.data);
    }
    check_cancelled(sink)?;
    sink.progress(30);
    let compressed = brotli_compress(&stream, BrotliEncoderMode::BROTLI_MODE_FONT, sink)?;
    sink.progress(80);
    let metadata = metadata_block(extras, None, sink)?;
    // Decoders size their output buffer from totalSfntSize, so it must cover both layouts.
    let rebuilt = sfnt::sfnt_size(planned.iter().map(|p| p.rebuilt_length));
    let original = sfnt::sfnt_size(font.tables.iter().map(|t| t.data.len()));
    let fixed = Header {
        flavor: font.flavor,
        version: extras.version,
        total_sfnt: rebuilt.max(original),
        num_tables: planned.len(),
    };
    assemble(
        fixed,
        &directory,
        &compressed,
        metadata.as_ref().map(|(m, n)| (m.as_slice(), *n)),
        extras.private.as_deref(),
    )
}

/// Recompresses a decoded WOFF2 at maximum Brotli without touching its directory or transforms.
pub(crate) fn recompress(decoded: &Decoded, extras: &Extras, sink: &dyn ProgressSink) -> Result<Vec<u8>, CodecError> {
    let compressed = brotli_compress(&decoded.stream, BrotliEncoderMode::BROTLI_MODE_FONT, sink)?;
    let metadata = metadata_block(extras, decoded.metadata_compressed.as_deref(), sink)?;
    let fixed = Header {
        flavor: decoded.font.flavor,
        version: extras.version,
        total_sfnt: decoded.total_sfnt as usize,
        num_tables: decoded.font.tables.len(),
    };
    assemble(
        fixed,
        &decoded.directory,
        &compressed,
        metadata.as_ref().map(|(m, n)| (m.as_slice(), *n)),
        extras.private.as_deref(),
    )
}

/// The decompressed table stream, for checking a recompressed file without re-deriving tables.
pub(crate) fn stream(decoded: &Decoded) -> &[u8] {
    &decoded.stream
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base128_roundtrip_and_rejects() {
        for value in [0u32, 1, 127, 128, 16_383, 16_384, 0x0FFF_FFFF, u32::MAX] {
            let mut out = Vec::new();
            write_base128(&mut out, value);
            let mut at = 0;
            assert_eq!(read_base128(&out, &mut at), Some(value));
            assert_eq!(at, out.len());
        }
        assert_eq!(read_base128(&[0x80, 0x01], &mut 0), None, "leading zero");
        assert_eq!(read_base128(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F], &mut 0), None, "overflow");
        assert_eq!(read_base128(&[0x81, 0x81, 0x81, 0x81, 0x81], &mut 0), None, "too long");
    }

    #[test]
    fn known_tags_are_unique() {
        for (i, a) in KNOWN_TAGS.iter().enumerate() {
            assert!(KNOWN_TAGS[i + 1..].iter().all(|b| b != a));
        }
    }
}
