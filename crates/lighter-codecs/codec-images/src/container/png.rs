//! PNG chunk walking and metadata chunks.

use lighter_plugin_sdk::CodecError;

pub(crate) const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// One chunk of a PNG stream.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Chunk<'a> {
    pub name: [u8; 4],
    pub data: &'a [u8],
}

/// All chunks up to and including IEND. Bytes after IEND are ignored.
pub(crate) fn chunks(data: &[u8]) -> Result<Vec<Chunk<'_>>, CodecError> {
    if !data.starts_with(SIGNATURE) {
        return Err(CodecError::Corrupt("not a PNG file (bad signature)".into()));
    }
    let mut out = Vec::new();
    let mut at = SIGNATURE.len();
    loop {
        let Some(head) = data.get(at..at + 8) else {
            return Err(CodecError::Corrupt("PNG is truncated (missing IEND)".into()));
        };
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let name = [head[4], head[5], head[6], head[7]];
        if !name.iter().all(u8::is_ascii_alphabetic) {
            return Err(CodecError::Corrupt(format!("PNG chunk at byte {at} has an invalid name")));
        }
        let body = at + 8;
        let Some(chunk_data) = data.get(body..body.saturating_add(len)) else {
            return Err(CodecError::Corrupt(format!("PNG chunk {} is truncated", String::from_utf8_lossy(&name))));
        };
        if data.len() < body + len + 4 {
            return Err(CodecError::Corrupt("PNG is truncated (missing chunk checksum)".into()));
        }
        out.push(Chunk { name, data: chunk_data });
        at = body + len + 4;
        if &name == b"IEND" {
            return Ok(out);
        }
    }
}

/// Bytes of filtered scanline data (before deflate) of the image described by IHDR, which must be
/// the first chunk.
pub(crate) fn raw_size(data: &[u8]) -> Option<u64> {
    let ihdr = data.get(SIGNATURE.len()..SIGNATURE.len() + 8 + 13)?;
    if &ihdr[4..8] != b"IHDR" {
        return None;
    }
    let w = u64::from(u32::from_be_bytes(ihdr[8..12].try_into().ok()?));
    let h = u64::from(u32::from_be_bytes(ihdr[12..16].try_into().ok()?));
    let channels = match ihdr[17] {
        0 | 3 => 1,
        4 => 2,
        2 => 3,
        6 => 4,
        _ => return None,
    };
    let bits_per_row = w * channels * u64::from(ihdr[16]);
    Some(h * (1 + bits_per_row.div_ceil(8)))
}

/// Builds a chunk with its CRC.
pub(crate) fn write_chunk(out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(data);
    let crc = crc32(&[name.as_slice(), data]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(parts: &[&[u8]]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (n, v) in t.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *v = c;
        }
        t
    });
    let mut crc = 0xFFFF_FFFFu32;
    for part in parts {
        for &b in *part {
            crc = table[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
        }
    }
    crc ^ 0xFFFF_FFFF
}

/// Chunks that change how pixels are displayed and survive Strip mode.
pub(crate) const DISPLAY_CHUNKS: &[&[u8; 4]] = &[
    b"PLTE", b"tRNS", b"cHRM", b"gAMA", b"iCCP", b"sRGB", b"sBIT", b"cICP", b"mDCV", b"cLLI", b"pHYs", b"acTL",
    b"fcTL", b"fdAT",
];

/// Text chunks with this keyword hold an XMP packet.
#[cfg(test)]
pub(crate) fn is_xmp_itxt(data: &[u8]) -> bool {
    data.starts_with(crate::meta::XMP_PNG_KEYWORD) && data.get(crate::meta::XMP_PNG_KEYWORD.len()) == Some(&0)
}

/// An uncompressed iTXt chunk body carrying an XMP packet.
pub(crate) fn xmp_itxt(xmp: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(xmp.len() + 24);
    v.extend_from_slice(crate::meta::XMP_PNG_KEYWORD);
    // NUL, compression flag 0, method 0, empty language tag, empty translated keyword.
    v.extend_from_slice(&[0, 0, 0, 0, 0]);
    v.extend_from_slice(xmp);
    v
}

/// True for an APNG (animation control chunk before the image data).
#[cfg(test)]
pub(crate) fn is_apng(chunks: &[Chunk<'_>]) -> bool {
    chunks.iter().take_while(|c| &c.name != b"IDAT").any(|c| &c.name == b"acTL")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_size_counts_filter_bytes_and_packed_rows() {
        let mut png = SIGNATURE.to_vec();
        let ihdr = |w: u32, h: u32, depth: u8, colour: u8| {
            [&w.to_be_bytes()[..], &h.to_be_bytes(), &[depth, colour, 0, 0, 0]].concat()
        };
        write_chunk(&mut png, b"IHDR", &ihdr(10, 4, 8, 6));
        assert_eq!(raw_size(&png), Some(4 * (1 + 40)));
        let mut packed = SIGNATURE.to_vec();
        write_chunk(&mut packed, b"IHDR", &ihdr(10, 4, 4, 3));
        assert_eq!(raw_size(&packed), Some(4 * (1 + 5)));
        assert_eq!(raw_size(b"\x89PNG\r\n\x1a\n"), None);
    }

    #[test]
    fn crc_matches_known_value() {
        // CRC of "IEND" with empty data is the well-known AE426082.
        let mut out = Vec::new();
        write_chunk(&mut out, b"IEND", &[]);
        assert_eq!(&out[8..], &[0xAE, 0x42, 0x60, 0x82]);
    }

    #[test]
    fn walks_and_rejects_truncation() {
        let mut png = SIGNATURE.to_vec();
        write_chunk(&mut png, b"IHDR", &[0; 13]);
        write_chunk(&mut png, b"iTXt", &xmp_itxt(b"<x/>"));
        write_chunk(&mut png, b"IEND", &[]);
        let c = chunks(&png).unwrap();
        assert_eq!(c.len(), 3);
        assert!(is_xmp_itxt(c[1].data));
        assert!(!is_apng(&c));
        assert!(chunks(&png[..png.len() - 6]).is_err());
        assert!(chunks(b"nope").is_err());
    }
}
