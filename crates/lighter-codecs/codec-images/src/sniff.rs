//! Magic-number detection for the raster formats.

use crate::ImageFormat;

/// Confidence values: binary magic is ≥ 200, weaker evidence lower.
const PNG: u8 = 250;
const GIF: u8 = 250;
const WEBP: u8 = 250;
const JXL_CONTAINER: u8 = 250;
const AVIF: u8 = 240;
const JPEG: u8 = 230;
const HEIC: u8 = 230;
const TIFF: u8 = 220;
const BMP: u8 = 210;
const JXL_CODESTREAM: u8 = 200;
/// A generic `mif1` HEIF without a codec brand is most likely HEIC, but not certainly.
const HEIF_GENERIC: u8 = 150;

const JXL_SIGNATURE: &[u8] = &[0, 0, 0, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A];

/// Detects the format of `header` (the first bytes of a file) and the confidence.
pub(crate) fn detect(header: &[u8]) -> Option<(ImageFormat, u8)> {
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((ImageFormat::Png, PNG));
    }
    if header.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some((ImageFormat::Jpeg, JPEG));
    }
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        return Some((ImageFormat::Gif, GIF));
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return Some((ImageFormat::WebP, WEBP));
    }
    if header.starts_with(JXL_SIGNATURE) {
        return Some((ImageFormat::Jxl, JXL_CONTAINER));
    }
    if header.starts_with(&[0xFF, 0x0A]) {
        return Some((ImageFormat::Jxl, JXL_CODESTREAM));
    }
    if let Some(found) = heif(header) {
        return Some(found);
    }
    if is_tiff(header) {
        return (!is_camera_raw(header)).then_some((ImageFormat::Tiff, TIFF));
    }
    if is_bmp(header) {
        return Some((ImageFormat::Bmp, BMP));
    }
    None
}

/// Confidence that `header` is `format`.
pub(crate) fn confidence(format: ImageFormat, header: &[u8]) -> u8 {
    match detect(header) {
        Some((f, c)) if f == format => c,
        _ => 0,
    }
}

fn heif(header: &[u8]) -> Option<(ImageFormat, u8)> {
    if header.len() < 16 || &header[4..8] != b"ftyp" {
        return None;
    }
    let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if !(16..=4096).contains(&size) {
        return None;
    }
    let end = size.min(header.len());
    // Major brand, then compatible brands after the 4-byte minor version.
    let brands = std::iter::once(&header[8..12]).chain(header[16..end].chunks_exact(4));
    let (mut avif, mut hevc, mut generic) = (false, false, false);
    for brand in brands {
        match brand {
            b"avif" | b"avis" => avif = true,
            b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" => hevc = true,
            b"mif1" | b"msf1" => generic = true,
            _ => {}
        }
    }
    if avif {
        Some((ImageFormat::Avif, AVIF))
    } else if hevc {
        Some((ImageFormat::Heic, HEIC))
    } else if generic {
        Some((ImageFormat::Heic, HEIF_GENERIC))
    } else {
        None
    }
}

fn is_tiff(h: &[u8]) -> bool {
    h.starts_with(b"II*\0") || h.starts_with(b"MM\0*") || h.starts_with(b"II+\0") || h.starts_with(b"MM\0+")
}

/// Camera raw files are TIFF-structured but belong to raw developers, not to an optimizer.
fn is_camera_raw(h: &[u8]) -> bool {
    if h.len() >= 12 && &h[8..10] == b"CR" {
        return true;
    }
    // DNGVersion (50706) in IFD0 marks DNG and most raw-derived TIFFs.
    let big = h.starts_with(b"MM");
    let rd16 = |at: usize| {
        h.get(at..at + 2).map(|b| if big { u16::from_be_bytes([b[0], b[1]]) } else { u16::from_le_bytes([b[0], b[1]]) })
    };
    let rd32 = |at: usize| {
        h.get(at..at + 4).map(|b| {
            let a = [b[0], b[1], b[2], b[3]];
            if big { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) }
        })
    };
    if h.get(2..4) == Some(if big { &[0, 42] } else { &[42, 0] }) {
        let Some(ifd) = rd32(4).map(|v| v as usize) else { return false };
        let Some(count) = rd16(ifd) else { return false };
        for i in 0..usize::from(count).min(256) {
            match rd16(ifd + 2 + i * 12) {
                Some(50706) => return true,
                Some(_) => {}
                None => break,
            }
        }
    }
    false
}

fn is_bmp(h: &[u8]) -> bool {
    if h.len() < 26 || &h[..2] != b"BM" {
        return false;
    }
    let dib = u32::from_le_bytes([h[14], h[15], h[16], h[17]]);
    let reserved = u32::from_le_bytes([h[6], h[7], h[8], h[9]]);
    let pixel_offset = u32::from_le_bytes([h[10], h[11], h[12], h[13]]);
    matches!(dib, 12 | 16 | 40 | 52 | 56 | 64 | 108 | 124) && reserved == 0 && pixel_offset >= 14 + dib
}

/// File extensions of camera raw formats that are TIFF-structured.
pub(crate) const CAMERA_RAW_EXTENSIONS: &[&str] = &[
    "dng", "cr2", "nef", "nrw", "arw", "srf", "sr2", "orf", "rw2", "pef", "srw", "erf", "3fr", "mef", "mos", "dcr",
    "kdc", "iiq", "raw",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&((16 + compat.len() * 4) as u32).to_be_bytes());
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(major);
        v.extend_from_slice(&[0; 4]);
        for c in compat {
            v.extend_from_slice(*c);
        }
        v
    }

    #[test]
    fn detects_magic() {
        assert_eq!(detect(b"\x89PNG\r\n\x1a\n...."), Some((ImageFormat::Png, 250)));
        assert_eq!(detect(&[0xFF, 0xD8, 0xFF, 0xE0]), Some((ImageFormat::Jpeg, 230)));
        assert_eq!(detect(b"GIF89a.."), Some((ImageFormat::Gif, 250)));
        assert_eq!(detect(b"RIFF\0\0\0\0WEBPVP8 "), Some((ImageFormat::WebP, 250)));
        assert_eq!(detect(&[0xFF, 0x0A, 0x00]), Some((ImageFormat::Jxl, 200)));
        assert_eq!(detect(JXL_SIGNATURE), Some((ImageFormat::Jxl, 250)));
        assert_eq!(detect(&ftyp(b"avif", &[b"mif1"])), Some((ImageFormat::Avif, 240)));
        assert_eq!(detect(&ftyp(b"mif1", &[b"mif1", b"avif"])), Some((ImageFormat::Avif, 240)));
        assert_eq!(detect(&ftyp(b"heic", &[b"mif1", b"heic"])), Some((ImageFormat::Heic, 230)));
        assert_eq!(detect(&ftyp(b"mif1", &[b"mif1"])), Some((ImageFormat::Heic, 150)));
        assert_eq!(detect(&ftyp(b"isom", &[b"mp41"])), None);
        assert_eq!(detect(b"II*\0\x08\0\0\0\0\0"), Some((ImageFormat::Tiff, 220)));
        assert_eq!(detect(b"RIFF\0\0\0\0WAVE"), None);
    }

    #[test]
    fn rejects_camera_raw_and_bad_bmp() {
        let mut dng = b"II*\0\x08\0\0\0".to_vec();
        dng.extend_from_slice(&1u16.to_le_bytes());
        dng.extend_from_slice(&50706u16.to_le_bytes());
        dng.extend_from_slice(&[1, 0, 4, 0, 0, 0, 1, 4, 0, 0]);
        assert_eq!(detect(&dng), None);
        assert_eq!(detect(b"II*\0\x08\0\0\0CR\x02\0"), None);

        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&[0; 8]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&[0; 8]);
        assert_eq!(detect(&bmp), Some((ImageFormat::Bmp, 210)));
        bmp[14] = 99;
        assert_eq!(detect(&bmp), None);
    }
}
