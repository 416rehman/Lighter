//! SFNT (TrueType/OpenType) container: table directory parsing with bounds checks, and
//! building a font with correct checksums and `head.checkSumAdjustment`.

use std::collections::HashSet;

use lighter_plugin_sdk::CodecError;

use crate::common::corrupt;

pub(crate) type Tag = [u8; 4];

pub(crate) const TRUETYPE: u32 = 0x0001_0000;
pub(crate) const OPENTYPE_CFF: u32 = u32::from_be_bytes(*b"OTTO");
pub(crate) const APPLE_TRUE: u32 = u32::from_be_bytes(*b"true");
pub(crate) const COLLECTION: u32 = u32::from_be_bytes(*b"ttcf");

/// head.flags bit 11: the font went through a lossless, non-byte-exact transform (OpenType
/// spec; WOFF2 encoders set it when they transform glyf).
pub(crate) const LOSSLESS_TRANSFORM_FLAG: u16 = 1 << 11;

/// Tables (and fonts) larger than this are refused.
pub(crate) const MAX_FONT: usize = 256 << 20;
pub(crate) const MAX_TABLES: usize = 1024;

pub(crate) fn be16(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).map(|s| u16::from_be_bytes([s[0], s[1]]))
}

pub(crate) fn be32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// One table: tag and exact (unpadded) bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    pub(crate) tag: Tag,
    pub(crate) data: Vec<u8>,
}

/// A parsed font: flavor and tables in their original physical order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Font {
    pub(crate) flavor: u32,
    pub(crate) tables: Vec<Table>,
}

impl Font {
    pub(crate) fn table(&self, tag: &Tag) -> Option<&[u8]> {
        self.tables.iter().find(|t| &t.tag == tag).map(|t| t.data.as_slice())
    }

    pub(crate) fn table_mut(&mut self, tag: &Tag) -> Option<&mut Vec<u8>> {
        self.tables.iter_mut().find(|t| &t.tag == tag).map(|t| &mut t.data)
    }

    pub(crate) fn is_truetype(&self) -> bool {
        self.table(b"glyf").is_some() && self.table(b"loca").is_some()
    }
}

pub(crate) fn set_transform_flag(head: &mut [u8]) {
    if let Some(flags) = head.get_mut(16..18) {
        let value = u16::from_be_bytes([flags[0], flags[1]]) | LOSSLESS_TRANSFORM_FLAG;
        flags.copy_from_slice(&value.to_be_bytes());
    }
}

pub(crate) fn mark_transformed(font: &mut Font) {
    if let Some(head) = font.table_mut(b"head") {
        set_transform_flag(head);
    }
}

pub(crate) fn check_flavor(flavor: u32) -> Result<(), CodecError> {
    match flavor {
        TRUETYPE | OPENTYPE_CFF | APPLE_TRUE => Ok(()),
        COLLECTION => Err(CodecError::Unsupported("font collections (.ttc) are not optimized".into())),
        _ => Err(corrupt("not a TrueType or OpenType font")),
    }
}

/// Rejects repeated tags, which make "the" table ambiguous.
pub(crate) fn check_unique(tags: impl IntoIterator<Item = Tag>) -> Result<(), CodecError> {
    let mut seen = HashSet::new();
    for tag in tags {
        if !seen.insert(tag) {
            return Err(corrupt(format!("font has two '{}' tables", String::from_utf8_lossy(&tag))));
        }
    }
    Ok(())
}

pub(crate) fn parse(data: &[u8]) -> Result<Font, CodecError> {
    let truncated = || corrupt("font table directory is truncated");
    let flavor = be32(data, 0).ok_or_else(truncated)?;
    check_flavor(flavor)?;
    let count = usize::from(be16(data, 4).ok_or_else(truncated)?);
    if count == 0 || count > MAX_TABLES {
        return Err(corrupt("font has no tables"));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let at = 12 + 16 * i;
        let record = data.get(at..at + 16).ok_or_else(truncated)?;
        let tag: Tag = [record[0], record[1], record[2], record[3]];
        let offset = be32(record, 8).ok_or_else(truncated)? as usize;
        let length = be32(record, 12).ok_or_else(truncated)? as usize;
        let end = offset.checked_add(length).filter(|&end| end <= data.len());
        if end.is_none() {
            return Err(corrupt(format!(
                "font table '{}' runs past the end of the file",
                String::from_utf8_lossy(&tag)
            )));
        }
        entries.push((offset, tag, length));
    }
    check_unique(entries.iter().map(|e| e.1))?;
    entries.sort_unstable();
    let tables = entries
        .into_iter()
        .map(|(offset, tag, length)| Table { tag, data: data[offset..offset + length].to_vec() })
        .collect();
    Ok(Font { flavor, tables })
}

pub(crate) fn checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        sum = sum.wrapping_add(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    let rest = chunks.remainder();
    if !rest.is_empty() {
        let mut last = [0u8; 4];
        last[..rest.len()].copy_from_slice(rest);
        sum = sum.wrapping_add(u32::from_be_bytes(last));
    }
    sum
}

/// Checksum of a table as stored in the directory (`head` with its adjustment zeroed).
pub(crate) fn table_checksum(tag: &Tag, data: &[u8]) -> u32 {
    if tag == b"head" && data.len() >= 12 {
        let mut copy = data.to_vec();
        copy[8..12].fill(0);
        checksum(&copy)
    } else {
        checksum(data)
    }
}

/// Size of the SFNT `build` writes for these table lengths.
pub(crate) fn sfnt_size(lengths: impl IntoIterator<Item = usize>) -> usize {
    let mut count = 0;
    let mut size = 0;
    for len in lengths {
        count += 1;
        size += len.div_ceil(4) * 4;
    }
    12 + 16 * count + size
}

/// Writes the font: directory sorted by tag, table data in the given order, 4-byte aligned,
/// checksums and `head.checkSumAdjustment` recomputed.
pub(crate) fn build(font: &Font) -> Vec<u8> {
    let count = font.tables.len();
    let mut out = Vec::with_capacity(sfnt_size(font.tables.iter().map(|t| t.data.len())));
    let entry_selector = if count == 0 { 0 } else { 15 - (count as u16).leading_zeros() as u16 };
    let search_range = (1u16 << entry_selector) * 16;
    out.extend_from_slice(&font.flavor.to_be_bytes());
    out.extend_from_slice(&(count as u16).to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&((count as u16) * 16 - search_range).to_be_bytes());
    out.resize(12 + 16 * count, 0);

    let mut records: Vec<(Tag, u32, u32, u32)> = Vec::with_capacity(count);
    let mut head_at = None;
    for table in &font.tables {
        let offset = out.len();
        if &table.tag == b"head" && table.data.len() >= 12 {
            head_at = Some(offset);
        }
        out.extend_from_slice(&table.data);
        if &table.tag == b"head" && table.data.len() >= 12 {
            out[offset + 8..offset + 12].fill(0);
        }
        out.resize(out.len().div_ceil(4) * 4, 0);
        records.push((table.tag, table_checksum(&table.tag, &table.data), offset as u32, table.data.len() as u32));
    }
    records.sort_unstable_by_key(|r| r.0);
    for (i, (tag, sum, offset, length)) in records.into_iter().enumerate() {
        let at = 12 + 16 * i;
        out[at..at + 4].copy_from_slice(&tag);
        out[at + 4..at + 8].copy_from_slice(&sum.to_be_bytes());
        out[at + 8..at + 12].copy_from_slice(&offset.to_be_bytes());
        out[at + 12..at + 16].copy_from_slice(&length.to_be_bytes());
    }
    if let Some(at) = head_at {
        let adjustment = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out[at + 8..at + 12].copy_from_slice(&adjustment.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_then_parse() {
        let mut head = vec![0u8; 54];
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
        let font = Font {
            flavor: OPENTYPE_CFF,
            tables: vec![
                Table { tag: *b"head", data: head },
                Table { tag: *b"CFF ", data: vec![1, 2, 3] },
                Table { tag: *b"name", data: vec![9; 10] },
            ],
        };
        let bytes = build(&font);
        assert_eq!(bytes.len(), sfnt_size([54, 3, 10]));
        assert_eq!(checksum(&bytes), 0xB1B0_AFBA);
        let parsed = parse(&bytes).unwrap();
        assert_eq!(parsed.table(b"CFF "), Some(&[1u8, 2, 3][..]));
        assert_eq!(&parsed.table(b"head").unwrap()[12..16], &0x5F0F_3CF5u32.to_be_bytes());
        assert_eq!(&bytes[12..16], b"CFF ", "directory is sorted by tag");
    }

    #[test]
    fn rejects_bad_directories() {
        assert!(parse(b"ttcf\0\0\0\0").is_err());
        assert!(parse(&[0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]).is_err());
        let mut bytes = build(&Font { flavor: TRUETYPE, tables: vec![Table { tag: *b"name", data: vec![1; 8] }] });
        bytes[12 + 12..12 + 16].copy_from_slice(&1000u32.to_be_bytes());
        assert!(parse(&bytes).is_err());
    }
}
