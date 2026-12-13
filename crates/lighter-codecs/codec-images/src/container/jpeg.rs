//! JPEG marker segments: metadata extraction and frame information.

use lighter_plugin_sdk::CodecError;

use crate::meta::{Metadata, XMP_JPEG_SIGNATURE};

const ICC_SIGNATURE: &[u8] = b"ICC_PROFILE\0";
const IPTC_SIGNATURE: &[u8] = b"Photoshop 3.0\0";
const MPF_SIGNATURE: &[u8] = b"MPF\0";
/// ISO 21496-1 gain map metadata (APP2).
const ISO_GAIN_MAP_SIGNATURE: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
/// Namespace of Ultra HDR / Adobe gain map XMP.
const HDR_GAIN_MAP_NS: &[u8] = b"http://ns.adobe.com/hdr-gain-map/1.0/";

/// A marker segment before the first scan.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Segment<'a> {
    /// Marker code (the byte after 0xFF).
    pub marker: u8,
    /// Payload without the length field.
    pub data: &'a [u8],
}

/// Per-component sampling factors from the frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Component {
    pub id: u8,
    pub h: u8,
    pub v: u8,
}

/// What the headers say about a JPEG.
#[derive(Debug, Clone)]
pub(crate) struct JpegInfo<'a> {
    pub segments: Vec<Segment<'a>>,
    pub width: u32,
    pub height: u32,
    pub precision: u8,
    pub components: Vec<Component>,
    pub progressive: bool,
    pub arithmetic: bool,
    /// Adobe APP14 transform flag (0 = none/CMYK, 1 = YCbCr, 2 = YCCK).
    pub adobe_transform: Option<u8>,
    /// A Multi-Picture Format index (secondary images such as gain maps follow the primary).
    pub has_mpf: bool,
}

impl JpegInfo<'_> {
    pub(crate) fn is_cmyk(&self) -> bool {
        self.components.len() == 4
    }

    #[cfg(all(test, feature = "engine-native"))]
    pub(crate) fn is_gray(&self) -> bool {
        self.components.len() == 1
    }

    /// Chroma subsampling as (horizontal, vertical) factors of the luma component relative to
    /// the chroma components: (1,1) is 4:4:4, (2,2) is 4:2:0, (2,1) is 4:2:2.
    pub(crate) fn chroma_subsampling(&self) -> (u8, u8) {
        match self.components.as_slice() {
            [y, cb, cr] if cb.h == cr.h && cb.v == cr.v && cb.h > 0 && cb.v > 0 => (y.h / cb.h, y.v / cb.v),
            _ => (1, 1),
        }
    }

    /// Metadata from the APPn segments.
    pub(crate) fn metadata(&self) -> Metadata {
        let mut meta = Metadata::new();
        let mut icc_chunks: Vec<(u8, &[u8])> = Vec::new();
        for seg in &self.segments {
            match seg.marker {
                0xE1 if seg.data.starts_with(b"Exif\0") && meta.exif.is_none() => {
                    meta.set_exif(&seg.data[6.min(seg.data.len())..])
                }
                0xE1 if seg.data.starts_with(XMP_JPEG_SIGNATURE) && meta.xmp.is_none() => {
                    meta.xmp = Some(seg.data[XMP_JPEG_SIGNATURE.len()..].to_vec());
                }
                0xE2 if seg.data.starts_with(ICC_SIGNATURE) && seg.data.len() > ICC_SIGNATURE.len() + 2 => {
                    let seq = seg.data[ICC_SIGNATURE.len()];
                    icc_chunks.push((seq, &seg.data[ICC_SIGNATURE.len() + 2..]));
                }
                0xED if seg.data.starts_with(IPTC_SIGNATURE) && meta.iptc.is_none() => {
                    meta.iptc = Some(seg.data.to_vec())
                }
                _ => {}
            }
        }
        if !icc_chunks.is_empty() {
            icc_chunks.sort_by_key(|c| c.0);
            let icc: Vec<u8> = icc_chunks.iter().flat_map(|c| c.1.iter().copied()).collect();
            meta.set_icc(icc);
        }
        meta
    }
}

/// Parses headers up to the first SOS.
pub(crate) fn parse(data: &[u8]) -> Result<JpegInfo<'_>, CodecError> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return Err(CodecError::Corrupt("not a JPEG file (missing start-of-image marker)".into()));
    }
    let mut info = JpegInfo {
        segments: Vec::new(),
        width: 0,
        height: 0,
        precision: 8,
        components: Vec::new(),
        progressive: false,
        arithmetic: false,
        adobe_transform: None,
        has_mpf: false,
    };
    let mut at = 2;
    let mut saw_frame = false;
    loop {
        // Fill bytes (repeated 0xFF) may precede a marker.
        while data.get(at) == Some(&0xFF) && data.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        let (Some(&0xFF), Some(&marker)) = (data.get(at), data.get(at + 1)) else {
            return Err(CodecError::Corrupt(format!("JPEG marker expected at byte {at}")));
        };
        at += 2;
        match marker {
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            0xD9 => return Err(CodecError::Corrupt("JPEG has no image data (end-of-image before any scan)".into())),
            _ => {}
        }
        let Some(len_bytes) = data.get(at..at + 2) else {
            return Err(CodecError::Corrupt("JPEG header is truncated".into()));
        };
        let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
        if len < 2 {
            return Err(CodecError::Corrupt(format!("JPEG segment at byte {at} has an invalid length")));
        }
        let Some(payload) = data.get(at + 2..at + len) else {
            return Err(CodecError::Corrupt("JPEG header is truncated".into()));
        };
        at += len;
        match marker {
            0xDA => {
                if !saw_frame {
                    return Err(CodecError::Corrupt("JPEG scan before frame header".into()));
                }
                return Ok(info);
            }
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                if payload.len() < 6 {
                    return Err(CodecError::Corrupt("JPEG frame header is truncated".into()));
                }
                info.precision = payload[0];
                info.height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
                info.width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
                let n = usize::from(payload[5]);
                if payload.len() < 6 + n * 3 || n == 0 {
                    return Err(CodecError::Corrupt("JPEG frame header is truncated".into()));
                }
                info.components = (0..n)
                    .map(|i| {
                        let c = &payload[6 + i * 3..9 + i * 3];
                        Component { id: c[0], h: c[1] >> 4, v: c[1] & 0x0F }
                    })
                    .collect();
                if info.components.iter().any(|c| c.h == 0 || c.v == 0 || c.h > 4 || c.v > 4) {
                    return Err(CodecError::Corrupt("JPEG frame header has invalid sampling factors".into()));
                }
                info.progressive = matches!(marker, 0xC2 | 0xC6 | 0xCA | 0xCE);
                info.arithmetic = marker >= 0xC9;
                if matches!(marker, 0xC3 | 0xC7 | 0xCB | 0xCF) {
                    return Err(CodecError::Unsupported("lossless (SOF3) JPEG is not supported".into()));
                }
                saw_frame = true;
            }
            0xEE if payload.starts_with(b"Adobe") && payload.len() >= 12 => {
                info.adobe_transform = Some(payload[11]);
                info.segments.push(Segment { marker, data: payload });
            }
            0xE2 if payload.starts_with(b"MPF\0") => {
                info.has_mpf = true;
                info.segments.push(Segment { marker, data: payload });
            }
            _ => info.segments.push(Segment { marker, data: payload }),
        }
    }
}

/// APPn/COM segments to carry over in Keep mode, excluding those the encoder writes itself
/// (JFIF, Adobe, ICC) and the MPF index, which [`Mpf::attach`] handles.
pub(crate) fn keep_segments<'a, 'b>(info: &'b JpegInfo<'a>) -> impl Iterator<Item = &'b Segment<'a>> {
    info.segments.iter().filter(|s| match s.marker {
        0xE0 => !s.data.starts_with(b"JFIF\0") && !s.data.starts_with(b"JFXX\0"),
        0xE2 => !s.data.starts_with(ICC_SIGNATURE) && !s.data.starts_with(MPF_SIGNATURE),
        0xEE => !s.data.starts_with(b"Adobe"),
        0xE1 | 0xE3..=0xED | 0xEF | 0xFE => true,
        _ => false,
    })
}

/// Segments that describe an HDR gain map (Ultra HDR XMP, ISO 21496-1). They decide how the
/// image displays, so Strip mode keeps them like the ICC profile.
pub(crate) fn gain_map_segments<'a, 'b>(info: &'b JpegInfo<'a>) -> impl Iterator<Item = &'b Segment<'a>> {
    info.segments.iter().filter(|s| match s.marker {
        0xE1 => {
            s.data.starts_with(XMP_JPEG_SIGNATURE)
                && s.data.windows(HDR_GAIN_MAP_NS.len()).any(|w| w == HDR_GAIN_MAP_NS)
        }
        0xE2 => s.data.starts_with(ISO_GAIN_MAP_SIGNATURE),
        _ => false,
    })
}

/// Secondary images of a Multi-Picture Format file (HDR gain maps, depth maps, previews) and the
/// MPF index that locates them.
pub(crate) struct Mpf<'a> {
    /// The MPF APP2 payload (with signature).
    pub segment: &'a [u8],
    /// The images after the primary, in index order.
    images: Vec<&'a [u8]>,
}

/// A parsed MP Entry index.
struct MpIndex {
    big_endian: bool,
    /// Offset of the first entry within the segment payload.
    entries_at: usize,
    /// (size, offset) of each image.
    entries: Vec<(u32, u32)>,
}

fn mp_entries(segment: &[u8]) -> Option<MpIndex> {
    let tiff = segment.strip_prefix(MPF_SIGNATURE)?;
    let big = match tiff.get(..4)? {
        b"MM\0*" => true,
        b"II*\0" => false,
        _ => return None,
    };
    let u16_at = |at: usize| {
        tiff.get(at..at + 2)
            .map(|b| if big { u16::from_be_bytes([b[0], b[1]]) } else { u16::from_le_bytes([b[0], b[1]]) })
    };
    let u32_at = |at: usize| {
        tiff.get(at..at + 4).map(|b| {
            if big {
                u32::from_be_bytes([b[0], b[1], b[2], b[3]])
            } else {
                u32::from_le_bytes([b[0], b[1], b[2], b[3]])
            }
        })
    };
    let ifd = u32_at(4)? as usize;
    let count = usize::from(u16_at(ifd)?);
    let mut entries_at = None;
    let mut n = 0usize;
    for i in 0..count.min(64) {
        let e = ifd + 2 + i * 12;
        if u16_at(e)? == 0xB002 {
            let len = u32_at(e + 4)? as usize;
            n = len / 16;
            entries_at = Some(u32_at(e + 8)? as usize);
        }
    }
    let at = entries_at?;
    let entries =
        (0..n).map(|i| Some((u32_at(at + i * 16 + 4)?, u32_at(at + i * 16 + 8)?))).collect::<Option<Vec<_>>>()?;
    Some(MpIndex { big_endian: big, entries_at: MPF_SIGNATURE.len() + at, entries })
}

impl<'a> Mpf<'a> {
    /// The secondary images of `data`, `None` without an MPF index. A malformed index is an
    /// error so callers can say the images were dropped.
    pub(crate) fn find(data: &'a [u8], info: &JpegInfo<'a>) -> Result<Option<Self>, CodecError> {
        let Some(seg) = info.segments.iter().find(|s| s.marker == 0xE2 && s.data.starts_with(MPF_SIGNATURE)) else {
            return Ok(None);
        };
        let bad = || CodecError::Corrupt("the JPEG's multi-picture index is malformed".into());
        let entries = mp_entries(seg.data).ok_or_else(bad)?.entries;
        // Offsets count from the index's TIFF header, just after the signature.
        let base = (seg.data.as_ptr() as usize - data.as_ptr() as usize) + MPF_SIGNATURE.len();
        let mut images = Vec::with_capacity(entries.len().saturating_sub(1));
        for &(size, offset) in entries.iter().skip(1) {
            let start = base.checked_add(offset as usize).ok_or_else(bad)?;
            let image = data.get(start..start.checked_add(size as usize).ok_or_else(bad)?).ok_or_else(bad)?;
            if !image.starts_with(&[0xFF, 0xD8]) {
                return Err(bad());
            }
            images.push(image);
        }
        Ok(Some(Self { segment: seg.data, images }))
    }

    #[cfg(test)]
    pub(crate) fn images(&self) -> &[&'a [u8]] {
        &self.images
    }

    /// Appends the secondary images to `primary`, a re-coded primary image that carries this
    /// index's segment, and points the index at their new positions.
    pub(crate) fn attach(&self, mut primary: Vec<u8>) -> Result<Vec<u8>, CodecError> {
        let info = parse(&primary)?;
        let seg = info
            .segments
            .iter()
            .find(|s| s.marker == 0xE2 && s.data.starts_with(MPF_SIGNATURE))
            .ok_or_else(|| CodecError::Other("the multi-picture index was not written".into()))?;
        let seg_at = seg.data.as_ptr() as usize - primary.as_ptr() as usize;
        let MpIndex { big_endian: big, entries_at, entries } =
            mp_entries(seg.data).ok_or_else(|| CodecError::Other("the multi-picture index was not written".into()))?;
        drop(info);
        let base = seg_at + MPF_SIGNATURE.len();
        let put = |buf: &mut [u8], at: usize, v: u32| {
            buf[at..at + 4].copy_from_slice(&if big { v.to_be_bytes() } else { v.to_le_bytes() })
        };
        let mut next = primary.len();
        let mut patches = vec![(seg_at + entries_at + 4, primary.len() as u32), (seg_at + entries_at + 8, 0)];
        for (i, image) in self.images.iter().enumerate().take(entries.len().saturating_sub(1)) {
            let offset = u32::try_from(next - base)
                .map_err(|_| CodecError::LimitExceeded("JPEG is too large for its multi-picture index".into()))?;
            patches.push((seg_at + entries_at + (i + 1) * 16 + 8, offset));
            next += image.len();
        }
        for (at, v) in patches {
            put(&mut primary, at, v);
        }
        for image in &self.images {
            primary.extend_from_slice(image);
        }
        Ok(primary)
    }
}

/// Splits an ICC profile into APP2 payloads.
pub(crate) fn icc_segments(icc: &[u8]) -> Vec<Vec<u8>> {
    const MAX: usize = 65_533 - 14;
    let count = icc.len().div_ceil(MAX).max(1);
    icc.chunks(MAX)
        .enumerate()
        .map(|(i, part)| {
            let mut v = Vec::with_capacity(part.len() + 14);
            v.extend_from_slice(ICC_SIGNATURE);
            v.push((i + 1) as u8);
            v.push(count as u8);
            v.extend_from_slice(part);
            v
        })
        .collect()
}

/// An APP1 EXIF payload for TIFF-structured EXIF.
pub(crate) fn exif_segment(tiff: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(tiff.len() + 6);
    v.extend_from_slice(b"Exif\0\0");
    v.extend_from_slice(tiff);
    v
}

/// An APP1 XMP payload; `None` if the packet does not fit one segment.
pub(crate) fn xmp_segment(xmp: &[u8]) -> Option<Vec<u8>> {
    if xmp.len() + XMP_JPEG_SIGNATURE.len() > 65_533 {
        return None;
    }
    let mut v = Vec::with_capacity(xmp.len() + XMP_JPEG_SIGNATURE.len());
    v.extend_from_slice(XMP_JPEG_SIGNATURE);
    v.extend_from_slice(xmp);
    Some(v)
}

/// Rewrites the header of a JPEG with `segments` (marker, payload) in place of its APPn/COM
/// segments (JFIF and Adobe are kept), dropping secondary MPF images after the primary EOI.
/// The compressed data is copied untouched.
pub(crate) fn with_segments(data: &[u8], segments: &[(u8, Vec<u8>)]) -> Result<Vec<u8>, CodecError> {
    let scan = first_scan_offset(data).ok_or_else(|| CodecError::Corrupt("JPEG has no scan".into()))?;
    let end = primary_end(data, scan).unwrap_or(data.len());
    let mut out = Vec::with_capacity(end + segments.iter().map(|s| s.1.len() + 4).sum::<usize>());
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut inserted = false;
    let mut at = 2;
    while at + 4 <= scan {
        if data[at] != 0xFF {
            return Err(CodecError::Corrupt("JPEG header is malformed".into()));
        }
        let marker = data[at + 1];
        if marker == 0xFF {
            at += 1;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
        let whole = data.get(at..at + 2 + len).ok_or_else(|| CodecError::Corrupt("JPEG header is truncated".into()))?;
        let payload = &whole[4.min(whole.len())..];
        let jfif = marker == 0xE0 && (payload.starts_with(b"JFIF\0") || payload.starts_with(b"JFXX\0"));
        let adobe = marker == 0xEE && payload.starts_with(b"Adobe");
        let metadata = matches!(marker, 0xE0..=0xEF | 0xFE) && !jfif && !adobe;
        if !jfif && !inserted {
            for (m, p) in segments {
                if p.len() + 2 > usize::from(u16::MAX) {
                    return Err(CodecError::Other("JPEG metadata segment is too large".into()));
                }
                out.extend_from_slice(&[0xFF, *m]);
                out.extend_from_slice(&((p.len() + 2) as u16).to_be_bytes());
                out.extend_from_slice(p);
            }
            inserted = true;
        }
        if !metadata {
            out.extend_from_slice(whole);
        }
        at += 2 + len;
    }
    out.extend_from_slice(&data[scan..end]);
    Ok(out)
}

/// Offset just past the primary image's EOI (bytes after it are secondary MPF images or junk).
/// `scan_start` is the offset of the first SOS marker. Walks marker segments by their lengths
/// and entropy-coded data by its markers, so `FF D9` inside a table, comment or APPn segment
/// between progressive scans is not mistaken for the end.
pub(crate) fn primary_end(data: &[u8], scan_start: usize) -> Option<usize> {
    let mut at = scan_start;
    loop {
        if *data.get(at)? != 0xFF {
            return None;
        }
        let marker = *data.get(at + 1)?;
        match marker {
            // Fill byte before a marker.
            0xFF => at += 1,
            0xD9 => return Some(at + 2),
            // Markers without a length.
            0x01 | 0xD0..=0xD7 => at += 2,
            _ => {
                let len = usize::from(u16::from_be_bytes([*data.get(at + 2)?, *data.get(at + 3)?]));
                if len < 2 {
                    return None;
                }
                at += 2 + len;
                if marker == 0xDA {
                    // Entropy-coded data runs to the next marker other than a stuffed zero or a
                    // restart marker.
                    loop {
                        let next = at + data.get(at..)?.iter().position(|&b| b == 0xFF)?;
                        match *data.get(next + 1)? {
                            0x00 | 0xD0..=0xD7 => at = next + 2,
                            _ => {
                                at = next;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Byte offset of the first SOS marker.
pub(crate) fn first_scan_offset(data: &[u8]) -> Option<usize> {
    let mut at = 2;
    while at + 4 <= data.len() {
        if data[at] != 0xFF {
            return None;
        }
        let marker = data[at + 1];
        if marker == 0xFF {
            at += 1;
            continue;
        }
        if marker == 0xDA {
            return Some(at);
        }
        let len = usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
        at += 2 + len;
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Header segments of a tiny baseline 3-component JPEG (no entropy data).
    pub(crate) fn header(app: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8];
        for (m, payload) in app {
            v.extend_from_slice(&[0xFF, *m]);
            v.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            v.extend_from_slice(payload);
        }
        v.extend_from_slice(&[0xFF, 0xC0, 0, 17, 8, 0, 16, 0, 32, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        v.extend_from_slice(&[0xFF, 0xDA, 0, 2]);
        v
    }

    #[test]
    fn parses_frame_and_metadata() {
        let exif = crate::meta::tests::sample_exif(6);
        let mut icc = vec![0u8; 200];
        icc[..4].copy_from_slice(&200u32.to_be_bytes());
        icc[16..20].copy_from_slice(b"RGB ");
        icc[36..40].copy_from_slice(b"acsp");
        let segs = icc_segments(&icc);
        let data = header(&[
            (0xE1, exif_segment(&exif)),
            (0xE1, xmp_segment(b"<x:xmpmeta/>").unwrap()),
            (0xE2, segs[0].clone()),
            (0xE2, b"MPF\0II*\0".to_vec()),
            (0xFE, b"comment".to_vec()),
        ]);
        let info = parse(&data).unwrap();
        assert_eq!((info.width, info.height), (32, 16));
        assert_eq!(info.chroma_subsampling(), (2, 2));
        assert!(info.has_mpf && !info.progressive && !info.is_cmyk());
        let meta = info.metadata();
        assert_eq!(meta.orientation, 6);
        assert_eq!(meta.icc.as_deref(), Some(&icc[..]));
        assert_eq!(meta.xmp.as_deref(), Some(&b"<x:xmpmeta/>"[..]));
        let kept: Vec<u8> = keep_segments(&info).map(|s| s.marker).collect();
        assert_eq!(kept, [0xE1, 0xE1, 0xFE]);
        assert_eq!(first_scan_offset(&data), Some(data.len() - 4));
    }

    #[test]
    fn primary_end_skips_markers_inside_segments() {
        let sos = [0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 63, 0];
        let mut data = vec![0xFF, 0xD8];
        let scan = data.len();
        data.extend_from_slice(&sos);
        // Entropy data with a stuffed zero and a restart marker.
        data.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56]);
        // A table and a comment between progressive scans that happen to hold FF D9.
        data.extend_from_slice(&[0xFF, 0xC4, 0, 6, 0xFF, 0xD9, 1, 2]);
        data.extend_from_slice(&[0xFF, 0xFE, 0, 5, 0xFF, 0xD9, 0]);
        data.extend_from_slice(&sos);
        data.extend_from_slice(&[0x78, 0xFF, 0x00, 0xFF, 0xFF, 0xD9]);
        let end = data.len();
        // A secondary image follows.
        data.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xD9]);
        assert_eq!(primary_end(&data, scan), Some(end));
        assert_eq!(primary_end(&data[..end - 1], scan), None);
        assert_eq!(primary_end(&data, scan + 1), None);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"\xFF\xD8\x00\x00").is_err());
        assert!(parse(b"\xFF\xD8\xFF\xE1\x00").is_err());
        assert!(parse(b"\xFF\xD8\xFF\xD9").is_err());
        assert!(parse(b"PNG").is_err());
    }
}
