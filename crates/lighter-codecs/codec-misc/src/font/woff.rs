//! WOFF 1.0: per-table zlib streams around an SFNT. Decoding is exact (tables come back byte for
//! byte); encoding recompresses every table with zopfli.

use lighter_plugin_sdk::{CodecError, ProgressSink};

use super::sfnt::{self, Font, Table, Tag, be16, be32};
use crate::common::{check_cancelled, corrupt, limit};
use crate::deflate::{Effort, inflate_zlib_exact, zlib};

pub(crate) const SIGNATURE: &[u8; 4] = b"wOFF";
const HEADER: usize = 44;
const ENTRY: usize = 20;
const MAX_METADATA: usize = 16 << 20;

/// Optional blocks that WOFF and WOFF2 carry next to the font.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Extras {
    /// Extended metadata XML, uncompressed.
    pub(crate) metadata: Option<Vec<u8>>,
    pub(crate) private: Option<Vec<u8>>,
    pub(crate) version: [u16; 2],
}

impl Extras {
    pub(crate) fn is_empty(&self) -> bool {
        self.metadata.is_none() && self.private.is_none()
    }

    pub(crate) fn stripped(&self) -> Self {
        Self { metadata: None, private: None, version: self.version }
    }
}

fn block(data: &[u8], offset: u32, length: u32, what: &str) -> Result<Option<Vec<u8>>, CodecError> {
    if offset == 0 || length == 0 {
        return Ok(None);
    }
    let (offset, length) = (offset as usize, length as usize);
    let bytes = data
        .get(offset..offset.saturating_add(length))
        .ok_or_else(|| corrupt(format!("WOFF {what} block runs past the end of the file")))?;
    Ok(Some(bytes.to_vec()))
}

pub(crate) fn decode(data: &[u8]) -> Result<(Font, Extras), CodecError> {
    let short = || corrupt("WOFF header is truncated");
    if data.len() < HEADER || &data[..4] != SIGNATURE {
        return Err(corrupt("not a WOFF font"));
    }
    let flavor = be32(data, 4).ok_or_else(short)?;
    sfnt::check_flavor(flavor)?;
    if be32(data, 8).ok_or_else(short)? as usize != data.len() {
        return Err(corrupt("WOFF length field does not match the file size (truncated download?)"));
    }
    let count = usize::from(be16(data, 12).ok_or_else(short)?);
    if count == 0 || count > sfnt::MAX_TABLES {
        return Err(corrupt("WOFF font has no tables or an implausible number of them"));
    }
    let version = [be16(data, 20).ok_or_else(short)?, be16(data, 22).ok_or_else(short)?];
    let field = |at| be32(data, at).ok_or_else(short);
    let (meta_offset, meta_length, meta_orig) = (field(24)?, field(28)?, field(32)?);
    let (priv_offset, priv_length) = (field(36)?, field(40)?);

    let mut entries = Vec::with_capacity(count);
    let mut total = 0usize;
    for i in 0..count {
        let at = HEADER + ENTRY * i;
        let record = data.get(at..at + ENTRY).ok_or_else(|| corrupt("WOFF table directory is truncated"))?;
        let tag: Tag = [record[0], record[1], record[2], record[3]];
        let offset = be32(record, 4).ok_or_else(short)? as usize;
        let comp = be32(record, 8).ok_or_else(short)? as usize;
        let orig = be32(record, 12).ok_or_else(short)? as usize;
        if comp > orig || offset.checked_add(comp).is_none_or(|end| end > data.len()) {
            return Err(corrupt(format!(
                "WOFF table '{}' has an invalid size or offset",
                String::from_utf8_lossy(&tag)
            )));
        }
        total = total.saturating_add(orig);
        if total > sfnt::MAX_FONT {
            return Err(limit(format!("WOFF font expands beyond {} MiB", sfnt::MAX_FONT >> 20)));
        }
        entries.push((offset, tag, comp, orig));
    }
    sfnt::check_unique(entries.iter().map(|e| e.1))?;
    entries.sort_unstable();
    let mut tables = Vec::with_capacity(count);
    for (offset, tag, comp, orig) in entries {
        let stored = &data[offset..offset + comp];
        let bytes = if comp == orig {
            stored.to_vec()
        } else {
            inflate_zlib_exact(stored, orig).map_err(|e| {
                corrupt(format!("WOFF table '{}' does not decompress: {}", String::from_utf8_lossy(&tag), e.message()))
            })?
        };
        tables.push(Table { tag, data: bytes });
    }

    let metadata = match block(data, meta_offset, meta_length, "metadata")? {
        Some(compressed) => {
            let orig = meta_orig as usize;
            if orig > MAX_METADATA {
                return Err(limit("WOFF metadata block is larger than 16 MiB"));
            }
            Some(
                inflate_zlib_exact(&compressed, orig)
                    .map_err(|e| corrupt(format!("WOFF metadata: {}", e.message())))?,
            )
        }
        None => None,
    };
    let private = block(data, priv_offset, priv_length, "private data")?;
    Ok((Font { flavor, tables }, Extras { metadata, private, version }))
}

fn pad4(out: &mut Vec<u8>) {
    out.resize(out.len().div_ceil(4) * 4, 0);
}

/// Writes a WOFF with every table compressed by zopfli (or stored when that is not smaller).
pub(crate) fn encode(
    font: &Font,
    extras: &Extras,
    effort: Effort,
    sink: &dyn ProgressSink,
) -> Result<Vec<u8>, CodecError> {
    let count = font.tables.len();
    let mut out = vec![0u8; HEADER + ENTRY * count];
    let mut records = Vec::with_capacity(count);
    for (i, table) in font.tables.iter().enumerate() {
        check_cancelled(sink)?;
        sink.progress((10 + 70 * i / count.max(1)) as u8);
        let packed = zlib(&table.data, effort, sink)?;
        let stored: &[u8] = if packed.len() < table.data.len() { &packed } else { &table.data };
        let offset = out.len();
        out.extend_from_slice(stored);
        pad4(&mut out);
        records.push((
            table.tag,
            offset as u32,
            stored.len() as u32,
            table.data.len() as u32,
            sfnt::table_checksum(&table.tag, &table.data),
        ));
    }
    records.sort_unstable_by_key(|r| r.0);
    for (i, (tag, offset, comp, orig, sum)) in records.into_iter().enumerate() {
        let at = HEADER + ENTRY * i;
        out[at..at + 4].copy_from_slice(&tag);
        for (j, value) in [offset, comp, orig, sum].into_iter().enumerate() {
            out[at + 4 + 4 * j..at + 8 + 4 * j].copy_from_slice(&value.to_be_bytes());
        }
    }
    let (mut meta, mut private) = ([0u32; 3], [0u32; 2]);
    if let Some(xml) = &extras.metadata {
        let packed = zlib(xml, effort, sink)?;
        meta = [out.len() as u32, packed.len() as u32, xml.len() as u32];
        out.extend_from_slice(&packed);
    }
    if let Some(bytes) = &extras.private {
        pad4(&mut out);
        private = [out.len() as u32, bytes.len() as u32];
        out.extend_from_slice(bytes);
    }
    let total_sfnt = sfnt::sfnt_size(font.tables.iter().map(|t| t.data.len()));
    let length = u32::try_from(out.len()).map_err(|_| limit("WOFF output exceeds 4 GiB"))?;
    let header = &mut out[..HEADER];
    header[..4].copy_from_slice(SIGNATURE);
    header[4..8].copy_from_slice(&font.flavor.to_be_bytes());
    header[8..12].copy_from_slice(&length.to_be_bytes());
    header[12..14].copy_from_slice(&(count as u16).to_be_bytes());
    header[16..20].copy_from_slice(&(total_sfnt as u32).to_be_bytes());
    header[20..22].copy_from_slice(&extras.version[0].to_be_bytes());
    header[22..24].copy_from_slice(&extras.version[1].to_be_bytes());
    for (j, value) in meta.into_iter().chain(private).enumerate() {
        header[24 + 4 * j..28 + 4 * j].copy_from_slice(&value.to_be_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use lighter_plugin_sdk::NullSink;
    use lighter_plugin_sdk::common::Intensity;

    use super::*;

    fn font() -> Font {
        Font {
            flavor: sfnt::OPENTYPE_CFF,
            tables: vec![
                Table { tag: *b"CFF ", data: b"glyph outlines ".repeat(40) },
                Table { tag: *b"head", data: vec![0; 54] },
                Table { tag: *b"name", data: vec![7, 1, 2] },
            ],
        }
    }

    #[test]
    fn roundtrip_with_blocks() {
        let extras = Extras {
            metadata: Some(br#"<metadata version="1.0"/>"#.to_vec()),
            private: Some(vec![1, 2, 3]),
            version: [2, 5],
        };
        let effort = Effort::new(Intensity::Balanced, 1000);
        let bytes = encode(&font(), &extras, effort, &NullSink).unwrap();
        let (decoded, got) = decode(&bytes).unwrap();
        let mut expected = font();
        expected.tables.sort_by_key(|t| t.tag);
        let mut decoded_sorted = decoded.clone();
        decoded_sorted.tables.sort_by_key(|t| t.tag);
        assert_eq!(decoded_sorted, expected);
        assert_eq!(got, extras);
        assert!(bytes.len() < 44 + 60 + 600);
    }

    #[test]
    fn rejects_damage() {
        let bytes = encode(&font(), &Extras::default(), Effort::new(Intensity::Lossless, 100), &NullSink).unwrap();
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        let mut wrong = bytes.clone();
        let at = HEADER + 4;
        wrong[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode(&wrong).is_err());
        let mut flipped = bytes;
        let first = be32(&flipped, HEADER + 4).unwrap() as usize;
        flipped[first + 3] ^= 0xFF;
        assert!(decode(&flipped).is_err());
    }
}
