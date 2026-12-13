//! Container recognition from the first ≤ 4 KiB: ISO-BMFF `ftyp` brands (plus legacy QuickTime
//! atoms), the EBML header's DocType, and the RIFF `AVI ` form type.
//!
//! Audio-only ISO-BMFF files belong to the audio codecs, so a brand of M4A/M4B/M4P/F4A/F4B, or a
//! complete `moov` in the header without a video track, yields no match. When the header shows
//! only part of the track list, the match is kept at a reduced confidence so a more specific
//! codec can still win, and the video codec copes with an audio-only file if nothing else does.

use crate::SourceKind;

/// Binary magic match (confidence ≥ 200).
const STRONG: u8 = 230;
/// Brand or atom layout that is very likely video but not certain.
const PLAUSIBLE: u8 = 200;
/// Visible tracks are audio only, but the header was cut before the track list ended.
const AUDIO_SO_FAR: u8 = 100;

/// Confidence that `header` is a container of `kind`.
pub(crate) fn confidence(kind: SourceKind, header: &[u8]) -> u8 {
    match kind {
        SourceKind::Mp4 | SourceKind::Mov => match iso(header) {
            Some((family, c)) if family == kind => c,
            _ => 0,
        },
        SourceKind::Matroska | SourceKind::WebM => match ebml(header) {
            Some((family, c)) if family == kind => c,
            _ => 0,
        },
        SourceKind::Avi => avi(header),
    }
}

fn avi(h: &[u8]) -> u8 {
    if h.len() >= 12 && &h[0..4] == b"RIFF" && &h[8..12] == b"AVI " { 240 } else { 0 }
}

// ---------------------------------------------------------------------------------------------
// ISO-BMFF / QuickTime

const AUDIO_BRANDS: &[&[u8; 4]] = &[b"M4A ", b"M4B ", b"M4P ", b"F4A ", b"F4B "];

/// HEIF/AVIF/JPEG 2000/camera-raw brands: still images, routed to the image codecs.
const IMAGE_BRANDS: &[&[u8; 4]] = &[
    b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs", b"mif1", b"mif2", b"msf1", b"miaf",
    b"MiHA", b"MiHB", b"MiHE", b"avif", b"avis", b"avio", b"crx ", b"jp2 ", b"jpx ", b"jpm ", b"jpxb", b"jxl ",
];

const VIDEO_BRANDS: &[&[u8; 4]] = &[
    b"isom", b"iso2", b"iso3", b"iso4", b"iso5", b"iso6", b"iso7", b"iso8", b"iso9", b"isoa", b"mp41", b"mp42",
    b"mp71", b"avc1", b"avc3", b"hvc1", b"hev1", b"av01", b"M4V ", b"M4VH", b"M4VP", b"3gp4", b"3gp5", b"3gp6",
    b"3gp7", b"3gp8", b"3gp9", b"3gg6", b"3ge6", b"3ge7", b"3gs7", b"3g2a", b"3g2b", b"3g2c", b"kddi", b"mmp4",
    b"MSNV", b"NDAS", b"NDSC", b"NDSH", b"NDSM", b"NDSP", b"NDSS", b"NDXC", b"NDXH", b"NDXM", b"NDXP", b"NDXS",
    b"XAVC", b"f4v ", b"F4V ", b"F4P ", b"dash", b"cmfc", b"cmf2", b"CAEP", b"caqv", b"ROSS", b"isml", b"piff",
    b"dby1", b"MFSM", b"mqt ",
];

/// Top-level atoms that may open a QuickTime file written without `ftyp`.
const LEGACY_QT_ATOMS: &[&[u8; 4]] = &[b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot"];

#[derive(Debug, Clone, Copy)]
struct BoxHeader {
    kind: [u8; 4],
    /// Offset of the payload.
    body: usize,
    /// Offset just past the box, `None` when the box runs to the end of the file.
    end: Option<u64>,
}

/// Parses the box header at `pos`. `None` when the bytes cannot be a box header.
fn box_at(buf: &[u8], pos: usize) -> Option<BoxHeader> {
    let head = buf.get(pos..pos.checked_add(8)?)?;
    let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let kind = [head[4], head[5], head[6], head[7]];
    if !kind.iter().all(|b| b.is_ascii_graphic() || *b == b' ' || *b == 0xA9) {
        return None;
    }
    let (body, end) = match size32 {
        0 => (pos + 8, None),
        1 => {
            let large = buf.get(pos + 8..pos + 16)?;
            let size = u64::from_be_bytes(large.try_into().ok()?);
            if size < 16 {
                return None;
            }
            (pos + 16, Some((pos as u64).checked_add(size)?))
        }
        2..=7 => return None,
        n => (pos + 8, Some(pos as u64 + u64::from(n))),
    };
    Some(BoxHeader { kind, body, end })
}

/// Children of the box spanning `[start, end)`. Stops at the end of `buf`; `truncated` is set
/// when a child (or the parent itself) continues beyond the bytes we have.
struct Children<'a> {
    buf: &'a [u8],
    pos: usize,
    end: u64,
    truncated: bool,
}

impl<'a> Children<'a> {
    fn new(buf: &'a [u8], start: usize, end: Option<u64>) -> Self {
        let end = end.unwrap_or(u64::MAX);
        Self { buf, pos: start, end, truncated: end > buf.len() as u64 }
    }
}

impl Iterator for Children<'_> {
    type Item = BoxHeader;

    fn next(&mut self) -> Option<BoxHeader> {
        if self.pos as u64 + 8 > self.end {
            return None;
        }
        let Some(header) = box_at(self.buf, self.pos) else {
            // Garbage or a header cut by the end of the buffer.
            self.truncated |= self.pos + 8 > self.buf.len();
            self.pos = usize::MAX / 2;
            return None;
        };
        let child_end = header.end.unwrap_or(self.end).min(self.end);
        if child_end > self.buf.len() as u64 {
            self.truncated = true;
        }
        self.pos = usize::try_from(child_end).unwrap_or(usize::MAX / 2).max(self.pos + 8);
        Some(header)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TrackSummary {
    video: bool,
    audio: bool,
    /// The whole `moov` was inside the header, so the summary is final.
    complete: bool,
}

/// Handler types of the tracks visible in a `moov` box.
fn moov_tracks(buf: &[u8], moov: BoxHeader) -> TrackSummary {
    let mut summary = TrackSummary::default();
    let mut tracks = Children::new(buf, moov.body, moov.end);
    for trak in tracks.by_ref().filter(|b| &b.kind == b"trak") {
        let mut inner = Children::new(buf, trak.body, trak.end);
        for mdia in inner.by_ref().filter(|b| &b.kind == b"mdia") {
            for hdlr in Children::new(buf, mdia.body, mdia.end).filter(|b| &b.kind == b"hdlr") {
                // version/flags (4) + pre_defined (4) + handler_type (4)
                if let Some(handler) = buf.get(hdlr.body + 8..hdlr.body + 12) {
                    summary.video |= handler == b"vide";
                    summary.audio |= handler == b"soun";
                }
            }
        }
    }
    summary.complete = !tracks.truncated;
    summary
}

fn brands(buf: &[u8], ftyp: BoxHeader) -> (Option<[u8; 4]>, Vec<[u8; 4]>) {
    let end = ftyp.end.map_or(buf.len(), |e| usize::try_from(e).unwrap_or(usize::MAX).min(buf.len()));
    let major = buf.get(ftyp.body..ftyp.body + 4).and_then(|b| b.try_into().ok());
    let compatible = buf
        .get(ftyp.body.saturating_add(8)..end.max(ftyp.body.saturating_add(8)))
        .unwrap_or(&[])
        .chunks_exact(4)
        .filter_map(|c| c.try_into().ok())
        .collect();
    (major, compatible)
}

fn contains(list: &[&[u8; 4]], brand: &[u8; 4]) -> bool {
    list.contains(&brand)
}

/// ISO-BMFF family (`Mp4` or `Mov`) and confidence.
fn iso(buf: &[u8]) -> Option<(SourceKind, u8)> {
    let first = box_at(buf, 0)?;
    let (family, mut confidence) = if &first.kind == b"ftyp" {
        let (major, compatible) = brands(buf, first);
        let major = major?;
        if contains(AUDIO_BRANDS, &major) || contains(IMAGE_BRANDS, &major) {
            return None;
        }
        if &major == b"qt  " {
            (SourceKind::Mov, STRONG)
        } else if contains(VIDEO_BRANDS, &major) {
            (SourceKind::Mp4, STRONG)
        } else if compatible.iter().any(|b| contains(IMAGE_BRANDS, b)) {
            return None;
        } else if compatible.iter().any(|b| b == b"qt  ") {
            (SourceKind::Mov, PLAUSIBLE)
        } else if compatible.iter().any(|b| contains(VIDEO_BRANDS, b)) {
            (SourceKind::Mp4, PLAUSIBLE)
        } else {
            return None;
        }
    } else if contains(LEGACY_QT_ATOMS, &first.kind) {
        let plausible = matches!(&first.kind, b"moov" | b"mdat")
            || Children::new(buf, 0, None).nth(1).is_some_and(|b| contains(LEGACY_QT_ATOMS, &b.kind));
        if !plausible {
            return None;
        }
        (SourceKind::Mov, PLAUSIBLE)
    } else {
        return None;
    };

    let mut top = Children::new(buf, 0, None);
    if let Some(moov) = top.by_ref().take(16).find(|b| &b.kind == b"moov") {
        let tracks = moov_tracks(buf, moov);
        if !tracks.video {
            if tracks.complete {
                return None;
            }
            if tracks.audio {
                confidence = AUDIO_SO_FAR;
            }
        }
    }
    Some((family, confidence))
}

// ---------------------------------------------------------------------------------------------
// EBML / Matroska

const EBML_HEADER: u32 = 0x1A45_DFA3;
const DOC_TYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_TYPE: u32 = 0x83;
const CLUSTER: u32 = 0x1F43_B675;

/// An element ID (marker bits kept) and its length in bytes.
fn ebml_id(buf: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *buf.get(pos)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 {
        return None;
    }
    let bytes = buf.get(pos..pos + len)?;
    Some((bytes.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b)), len))
}

/// An element size (marker bit removed), its length, and `None` for the reserved "unknown" size.
fn ebml_size(buf: &[u8], pos: usize) -> Option<(Option<u64>, usize)> {
    let first = *buf.get(pos)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let bytes = buf.get(pos..pos + len)?;
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut value = u64::from(first & mask);
    for b in &bytes[1..] {
        value = (value << 8) | u64::from(*b);
    }
    let all_ones = value == (1u64 << (7 * len)) - 1;
    Some((if all_ones { None } else { Some(value) }, len))
}

#[derive(Debug, Clone, Copy)]
struct Element {
    id: u32,
    body: usize,
    /// End offset, `None` for unknown-size elements.
    end: Option<u64>,
}

fn element_at(buf: &[u8], pos: usize) -> Option<Element> {
    let (id, id_len) = ebml_id(buf, pos)?;
    let (size, size_len) = ebml_size(buf, pos + id_len)?;
    let body = pos + id_len + size_len;
    let end = match size {
        Some(s) => Some((body as u64).checked_add(s)?),
        None => None,
    };
    Some(Element { id, body, end })
}

fn ebml(buf: &[u8]) -> Option<(SourceKind, u8)> {
    let header = element_at(buf, 0)?;
    if header.id != EBML_HEADER {
        return None;
    }
    let header_end = usize::try_from(header.end?).ok()?;
    let mut pos = header.body;
    let mut doc_type = None;
    while pos < header_end.min(buf.len()) {
        let el = element_at(buf, pos)?;
        let end = usize::try_from(el.end?).ok()?;
        if el.id == DOC_TYPE {
            let raw = buf.get(el.body..end.min(buf.len()))?;
            let text: Vec<u8> = raw.iter().copied().take_while(|b| *b != 0).collect();
            doc_type = Some(text);
        }
        pos = end;
    }
    let family = match doc_type.as_deref() {
        Some(b"matroska") => SourceKind::Matroska,
        Some(b"webm") => SourceKind::WebM,
        _ => return None,
    };
    let confidence = match matroska_tracks(buf, header_end) {
        Some(tracks) if !tracks.video && tracks.complete => AUDIO_SO_FAR,
        _ => STRONG,
    };
    Some((family, confidence))
}

/// Track types listed in the segment's `Tracks` element, when it lies inside the header.
fn matroska_tracks(buf: &[u8], segment_pos: usize) -> Option<TrackSummary> {
    let segment = element_at(buf, segment_pos)?;
    if segment.id != SEGMENT {
        return None;
    }
    let mut pos = segment.body;
    for _ in 0..32 {
        let el = element_at(buf, pos)?;
        if el.id == CLUSTER {
            return None;
        }
        let end = usize::try_from(el.end?).ok()?;
        if el.id == TRACKS {
            let mut summary = TrackSummary { complete: end <= buf.len(), ..Default::default() };
            let mut entry_pos = el.body;
            while entry_pos < end.min(buf.len()) {
                let Some(entry) = element_at(buf, entry_pos) else {
                    summary.complete = false;
                    break;
                };
                let Some(entry_end) = entry.end.and_then(|e| usize::try_from(e).ok()) else {
                    summary.complete = false;
                    break;
                };
                if entry.id == TRACK_ENTRY {
                    let mut field_pos = entry.body;
                    while field_pos < entry_end.min(buf.len()) {
                        let Some(field) = element_at(buf, field_pos) else { break };
                        let Some(field_end) = field.end.and_then(|e| usize::try_from(e).ok()) else { break };
                        if field.id == TRACK_TYPE {
                            match buf.get(field.body..field_end).and_then(|b| b.last()) {
                                Some(1) => summary.video = true,
                                Some(2) => summary.audio = true,
                                _ => {}
                            }
                        }
                        field_pos = field_end.max(field_pos + 1);
                    }
                }
                entry_pos = entry_end.max(entry_pos + 1);
            }
            return Some(summary);
        }
        pos = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut body = major.to_vec();
        body.extend_from_slice(&[0, 0, 2, 0]);
        for b in compatible {
            body.extend_from_slice(*b);
        }
        boxed(b"ftyp", &body)
    }

    fn trak(handler: &[u8; 4]) -> Vec<u8> {
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0u8; 12]);
        boxed(b"trak", &boxed(b"mdia", &boxed(b"hdlr", &hdlr)))
    }

    fn mp4(major: &[u8; 4], tracks: &[&[u8; 4]]) -> Vec<u8> {
        let mut out = ftyp(major, &[b"isom", b"mp42"]);
        let body: Vec<u8> = tracks.iter().flat_map(|t| trak(t)).collect();
        out.extend(boxed(b"moov", &body));
        out.extend(boxed(b"mdat", &[0u8; 64]));
        out
    }

    #[test]
    fn iso_brands() {
        assert_eq!(confidence(SourceKind::Mp4, &mp4(b"isom", &[b"vide", b"soun"])), STRONG);
        assert_eq!(confidence(SourceKind::Mov, &mp4(b"isom", &[b"vide"])), 0);
        assert_eq!(confidence(SourceKind::Mov, &mp4(b"qt  ", &[b"vide"])), STRONG);
        assert_eq!(confidence(SourceKind::Mp4, &mp4(b"qt  ", &[b"vide"])), 0);
        assert_eq!(confidence(SourceKind::Mp4, &mp4(b"M4V ", &[b"vide"])), STRONG);
        // moov at the end of the file: brand decides.
        assert_eq!(confidence(SourceKind::Mp4, &ftyp(b"mp42", &[b"isom"])), STRONG);
        // Unknown major brand, known compatible brand.
        assert_eq!(confidence(SourceKind::Mp4, &ftyp(b"zzzz", &[b"isom"])), PLAUSIBLE);
        assert_eq!(confidence(SourceKind::Mov, &ftyp(b"zzzz", &[b"qt  "])), PLAUSIBLE);
        assert_eq!(confidence(SourceKind::Mp4, &ftyp(b"zzzz", &[b"zzzz"])), 0);
    }

    #[test]
    fn audio_and_images_are_not_video() {
        assert_eq!(confidence(SourceKind::Mp4, &ftyp(b"M4A ", &[b"isom"])), 0);
        assert_eq!(confidence(SourceKind::Mp4, &ftyp(b"M4B ", &[b"isom"])), 0);
        assert_eq!(confidence(SourceKind::Mov, &ftyp(b"M4A ", &[b"qt  "])), 0);
        assert_eq!(confidence(SourceKind::Mp4, &ftyp(b"heic", &[b"mif1"])), 0);
        assert_eq!(confidence(SourceKind::Mp4, &ftyp(b"avif", &[b"mif1", b"miaf"])), 0);
        assert_eq!(confidence(SourceKind::Mp4, &ftyp(b"zzzz", &[b"mif1", b"isom"])), 0);
        // Complete moov without a video track: audio-only MP4.
        assert_eq!(confidence(SourceKind::Mp4, &mp4(b"mp42", &[b"soun"])), 0);
        assert_eq!(confidence(SourceKind::Mp4, &mp4(b"mp42", &[b"soun", b"vide"])), STRONG);
    }

    #[test]
    fn truncated_moov_with_audio_only_lowers_confidence() {
        let mut file = ftyp(b"mp42", &[b"isom"]);
        let mut body = trak(b"soun");
        body.extend(vec![0u8; 64]);
        let mut moov = ((body.len() + 8 + 100_000) as u32).to_be_bytes().to_vec();
        moov.extend_from_slice(b"moov");
        moov.extend(body);
        file.extend(moov);
        assert_eq!(confidence(SourceKind::Mp4, &file), AUDIO_SO_FAR);
    }

    #[test]
    fn legacy_quicktime() {
        let mut file = boxed(b"wide", &[]);
        file.extend(boxed(b"mdat", &[1, 2, 3]));
        assert_eq!(confidence(SourceKind::Mov, &file), PLAUSIBLE);
        let mut moov_first = boxed(b"moov", &trak(b"vide"));
        moov_first.extend(boxed(b"mdat", &[0; 8]));
        assert_eq!(confidence(SourceKind::Mov, &moov_first), PLAUSIBLE);
        // A lone `free` box followed by garbage is not QuickTime.
        let mut lone = boxed(b"free", &[]);
        lone.extend_from_slice(b"\x00\x00\x00\x02junk");
        assert_eq!(confidence(SourceKind::Mov, &lone), 0);
    }

    fn ebml_element(id: &[u8], body: &[u8]) -> Vec<u8> {
        assert!(body.len() < 0x4000);
        let mut out = id.to_vec();
        out.extend_from_slice(&(0x4000u16 | body.len() as u16).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn matroska(doc: &[u8], track_types: &[u8]) -> Vec<u8> {
        let mut out = ebml_element(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_element(&[0x42, 0x82], doc));
        let entries: Vec<u8> =
            track_types.iter().flat_map(|t| ebml_element(&[0xAE], &ebml_element(&[0x83], &[*t]))).collect();
        let tracks = ebml_element(&[0x16, 0x54, 0xAE, 0x6B], &entries);
        // Segment with unknown size, as live writers produce.
        out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        out.extend(ebml_element(&[0x15, 0x49, 0xA9, 0x66], &[]));
        out.extend(tracks);
        out.extend_from_slice(&[0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        out
    }

    #[test]
    fn ebml_doc_types() {
        assert_eq!(confidence(SourceKind::Matroska, &matroska(b"matroska", &[1, 2])), STRONG);
        assert_eq!(confidence(SourceKind::WebM, &matroska(b"matroska", &[1, 2])), 0);
        assert_eq!(confidence(SourceKind::WebM, &matroska(b"webm", &[1, 2])), STRONG);
        assert_eq!(confidence(SourceKind::Matroska, &matroska(b"matroska\0\0", &[1])), STRONG);
        assert_eq!(confidence(SourceKind::Matroska, &matroska(b"matroska", &[2])), AUDIO_SO_FAR);
        assert_eq!(confidence(SourceKind::Matroska, &matroska(b"mkv", &[1])), 0);
    }

    #[test]
    fn riff_avi() {
        assert_eq!(confidence(SourceKind::Avi, b"RIFF\x10\x00\x00\x00AVI LIST"), 240);
        assert_eq!(confidence(SourceKind::Avi, b"RIFF\x10\x00\x00\x00WAVEfmt "), 0);
        assert_eq!(confidence(SourceKind::Avi, b"RIFF"), 0);
    }

    #[test]
    fn garbage_and_truncation_never_panic() {
        let kinds = [SourceKind::Mp4, SourceKind::Mov, SourceKind::Matroska, SourceKind::WebM, SourceKind::Avi];
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut samples: Vec<Vec<u8>> = vec![
            mp4(b"isom", &[b"vide", b"soun"]),
            matroska(b"webm", &[1, 2]),
            ftyp(b"qt  ", &[]),
            vec![0, 0, 0, 1, b'f', b't', b'y', b'p', 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
            vec![0x1A, 0x45, 0xDF, 0xA3, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
            vec![0x1A, 0x45, 0xDF, 0xA3, 0x00],
        ];
        for len in [0usize, 1, 7, 64, 4096] {
            let random: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            samples.push(random);
        }
        for sample in &samples {
            for cut in 0..=sample.len().min(256) {
                for kind in kinds {
                    let _ = confidence(kind, &sample[..cut]);
                }
            }
            for kind in kinds {
                let _ = confidence(kind, sample);
            }
        }
    }
}
