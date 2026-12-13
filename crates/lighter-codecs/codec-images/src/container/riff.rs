//! WebP RIFF container: chunk listing, metadata chunks and VP8X assembly.

use lighter_plugin_sdk::CodecError;

const FLAG_ICC: u8 = 0x20;
const FLAG_ALPHA: u8 = 0x10;
const FLAG_EXIF: u8 = 0x08;
const FLAG_XMP: u8 = 0x04;
const FLAG_ANIMATION: u8 = 0x02;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Chunk<'a> {
    pub fourcc: [u8; 4],
    pub data: &'a [u8],
}

/// Top-level chunks of a WebP file.
pub(crate) fn chunks(data: &[u8]) -> Result<Vec<Chunk<'_>>, CodecError> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return Err(CodecError::Corrupt("not a WebP file (bad RIFF header)".into()));
    }
    let riff_len = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let end = (8 + riff_len).min(data.len());
    if 8 + riff_len > data.len() {
        return Err(CodecError::Corrupt("WebP is truncated".into()));
    }
    let mut out = Vec::new();
    let mut at = 12;
    while at + 8 <= end {
        let fourcc = [data[at], data[at + 1], data[at + 2], data[at + 3]];
        let len = u32::from_le_bytes([data[at + 4], data[at + 5], data[at + 6], data[at + 7]]) as usize;
        let body = at + 8;
        let Some(chunk) = data.get(body..body.saturating_add(len)).filter(|_| body + len <= end) else {
            return Err(CodecError::Corrupt(format!("WebP chunk {} is truncated", String::from_utf8_lossy(&fourcc))));
        };
        out.push(Chunk { fourcc, data: chunk });
        at = body + len + (len & 1);
    }
    if out.is_empty() {
        return Err(CodecError::Corrupt("WebP has no chunks".into()));
    }
    Ok(out)
}

/// Canvas size and alpha of a still image's bitstream chunk.
fn bitstream_info(chunks: &[Chunk<'_>]) -> Option<(u32, u32, bool)> {
    let has_alph = chunks.iter().any(|c| &c.fourcc == b"ALPH");
    for c in chunks {
        match &c.fourcc {
            b"VP8 " if c.data.len() >= 10 && c.data[3..6] == [0x9D, 0x01, 0x2A] => {
                let w = u32::from(u16::from_le_bytes([c.data[6], c.data[7]]) & 0x3FFF);
                let h = u32::from(u16::from_le_bytes([c.data[8], c.data[9]]) & 0x3FFF);
                return Some((w, h, has_alph));
            }
            b"VP8L" if c.data.len() >= 5 && c.data[0] == 0x2F => {
                let bits = u32::from_le_bytes([c.data[1], c.data[2], c.data[3], c.data[4]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                let alpha = (bits >> 28) & 1 == 1;
                return Some((w, h, alpha));
            }
            _ => {}
        }
    }
    None
}

/// Rebuilds `webp` with the given metadata chunks. Existing ICCP/EXIF/XMP chunks are replaced;
/// image chunks are kept in order, and unknown chunks (C2PA manifests, vendor data) only with
/// `keep_unknown`. Produces a simple-format file when no extended features remain.
pub(crate) fn with_metadata(
    webp: &[u8],
    icc: Option<&[u8]>,
    exif: Option<&[u8]>,
    xmp: Option<&[u8]>,
    keep_unknown: bool,
) -> Result<Vec<u8>, CodecError> {
    let all = chunks(webp)?;
    let body: Vec<Chunk<'_>> = all
        .iter()
        .copied()
        .filter(|c| match &c.fourcc {
            b"VP8X" | b"ICCP" | b"EXIF" | b"XMP " => false,
            b"VP8 " | b"VP8L" | b"ALPH" | b"ANIM" | b"ANMF" => true,
            _ => keep_unknown,
        })
        .collect();
    let vp8x = all.iter().find(|c| &c.fourcc == b"VP8X");
    let animated = body.iter().any(|c| &c.fourcc == b"ANIM");
    let (width, height, alpha) = match vp8x {
        Some(x) if x.data.len() >= 10 => {
            let w = u32::from_le_bytes([x.data[4], x.data[5], x.data[6], 0]) + 1;
            let h = u32::from_le_bytes([x.data[7], x.data[8], x.data[9], 0]) + 1;
            let alpha = x.data[0] & FLAG_ALPHA != 0 || bitstream_info(&body).is_some_and(|b| b.2);
            (w, h, alpha)
        }
        _ => bitstream_info(&body).ok_or_else(|| CodecError::Corrupt("WebP has no image data".into()))?,
    };
    let extended =
        animated || icc.is_some() || exif.is_some() || xmp.is_some() || body.iter().any(|c| &c.fourcc == b"ALPH");
    let mut out = Vec::with_capacity(webp.len() + icc.map_or(0, <[u8]>::len) + exif.map_or(0, <[u8]>::len) + 64);
    out.extend_from_slice(b"RIFF\0\0\0\0WEBP");
    if extended {
        let mut flags = 0u8;
        if icc.is_some() {
            flags |= FLAG_ICC;
        }
        if alpha {
            flags |= FLAG_ALPHA;
        }
        if exif.is_some() {
            flags |= FLAG_EXIF;
        }
        if xmp.is_some() {
            flags |= FLAG_XMP;
        }
        if animated {
            flags |= FLAG_ANIMATION;
        }
        let mut x = vec![flags, 0, 0, 0];
        x.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        x.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        push_chunk(&mut out, b"VP8X", &x);
        if let Some(icc) = icc {
            push_chunk(&mut out, b"ICCP", icc);
        }
    }
    for c in &body {
        push_chunk(&mut out, &c.fourcc, c.data);
    }
    if let Some(exif) = exif {
        push_chunk(&mut out, b"EXIF", exif);
    }
    if let Some(xmp) = xmp {
        push_chunk(&mut out, b"XMP ", xmp);
    }
    let riff_len = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_len.to_le_bytes());
    Ok(out)
}

fn push_chunk(out: &mut Vec<u8>, fourcc: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(fourcc);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(0);
    }
}

/// Metadata chunks of a WebP file: (ICC, EXIF, XMP).
/// ICC, EXIF and XMP chunk payloads.
pub(crate) type RiffMetadata<'a> = (Option<&'a [u8]>, Option<&'a [u8]>, Option<&'a [u8]>);

pub(crate) fn metadata<'a>(chunks: &[Chunk<'a>]) -> RiffMetadata<'a> {
    let find = |name: &[u8; 4]| chunks.iter().find(|c| &c.fourcc == name).map(|c| c.data);
    (find(b"ICCP"), find(b"EXIF"), find(b"XMP "))
}

/// True when the still image is coded losslessly (VP8L without a lossy VP8 chunk).
pub(crate) fn is_lossless(chunks: &[Chunk<'_>]) -> bool {
    let frames: Vec<&Chunk<'_>> = chunks.iter().filter(|c| matches!(&c.fourcc, b"VP8 " | b"VP8L" | b"ANMF")).collect();
    !frames.is_empty()
        && frames.iter().all(|c| match &c.fourcc {
            b"VP8L" => true,
            b"ANMF" => anmf_is_lossless(c.data),
            _ => false,
        })
}

fn anmf_is_lossless(data: &[u8]) -> bool {
    // 16-byte frame header, then sub-chunks.
    let mut at = 16;
    let mut lossless = false;
    while at + 8 <= data.len() {
        let len = u32::from_le_bytes([data[at + 4], data[at + 5], data[at + 6], data[at + 7]]) as usize;
        match &data[at..at + 4] {
            b"VP8L" => lossless = true,
            b"VP8 " => return false,
            _ => {}
        }
        at += 8 + len + (len & 1);
    }
    lossless
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A simple-format WebP whose VP8L header declares 2×1 without alpha; only the container
    /// and header are read here.
    const TINY_VP8L: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x1E, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38, 0x4C, 0x11, 0x00,
        0x00, 0x00, 0x2F, 0x01, 0x00, 0x00, 0x00, 0x07, 0x50, 0x88, 0x88, 0x08, 0x02, 0x00, 0x00, 0x40, 0x41, 0x14,
        0x00, 0x00,
    ];

    #[test]
    fn adds_and_strips_metadata_chunks() {
        let base = chunks(TINY_VP8L).unwrap();
        assert_eq!(base.len(), 1);
        assert!(is_lossless(&base));
        let with = with_metadata(TINY_VP8L, Some(b"icc!"), Some(b"MM\0*exif"), Some(b"<x/>"), false).unwrap();
        let c = chunks(&with).unwrap();
        let names: Vec<&[u8; 4]> = c.iter().map(|c| &c.fourcc).collect();
        assert_eq!(names, [b"VP8X", b"ICCP", b"VP8L", b"EXIF", b"XMP "]);
        assert_eq!(c[0].data[0], FLAG_ICC | FLAG_EXIF | FLAG_XMP);
        assert_eq!(u32::from_le_bytes([c[0].data[4], c[0].data[5], c[0].data[6], 0]), 1);
        let (icc, exif, xmp) = metadata(&c);
        assert_eq!((icc, exif, xmp), (Some(&b"icc!"[..]), Some(&b"MM\0*exif"[..]), Some(&b"<x/>"[..])));
        let stripped = with_metadata(&with, Some(b"icc!"), None, None, false).unwrap();
        assert_eq!(metadata(&chunks(&stripped).unwrap()).1, None);
        assert_eq!(with_metadata(&with, None, None, None, false).unwrap(), TINY_VP8L);
    }

    #[test]
    fn rejects_truncation() {
        assert!(chunks(&TINY_VP8L[..20]).is_err());
        assert!(chunks(b"RIFF\x04\0\0\0WEBP").is_err());
    }
}
