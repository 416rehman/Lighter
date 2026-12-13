//! Magic-byte sniffing over the first ≤ 4 KiB. Exact container magic scores ≥ 200 (registry
//! contract); frame-sync formats need a chain of consistent frames to score that high.

/// Container family recognised from the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Wav,
    Aiff,
    Flac,
    /// MPEG-1/2/2.5 audio elementary stream (layers I-III).
    Mpa,
    Adts,
    Mp4,
    Ogg,
}

/// The best container match for a header, used by analysis independently of which codec the
/// registry routed the file to.
pub fn container(header: &[u8]) -> Option<Container> {
    let scores = [
        (Container::Wav, wav(header)),
        (Container::Aiff, aiff(header)),
        (Container::Flac, flac(header)),
        (Container::Mpa, mpa(header)),
        (Container::Adts, adts(header)),
        (Container::Mp4, m4a(header)),
        (Container::Ogg, ogg_audio(header).max(opus(header))),
    ];
    scores.iter().filter(|(_, s)| *s > 0).max_by_key(|(_, s)| *s).map(|(c, _)| *c)
}

pub fn wav(h: &[u8]) -> u8 {
    if h.len() >= 12 && matches!(&h[0..4], b"RIFF" | b"RF64" | b"BW64") && &h[8..12] == b"WAVE" { 250 } else { 0 }
}

pub fn aiff(h: &[u8]) -> u8 {
    if h.len() >= 12 && &h[0..4] == b"FORM" && matches!(&h[8..12], b"AIFF" | b"AIFC") { 250 } else { 0 }
}

pub fn flac(h: &[u8]) -> u8 {
    match after_id3(h) {
        Id3::Payload(rest) => flac_at(rest).min(220),
        Id3::Hidden => 0,
        Id3::Absent => flac_at(h),
    }
}

fn flac_at(h: &[u8]) -> u8 {
    if !h.starts_with(b"fLaC") {
        return 0;
    }
    match h.get(4..8) {
        // STREAMINFO must be the first metadata block and is always 34 bytes.
        Some(block) if block[0] & 0x7f == 0 && block[1..4] == [0, 0, 34] => 250,
        Some(_) => 0,
        None => 200,
    }
}

/// MPEG audio. An ID3v2 tag whose payload lies beyond the header is almost always MP3, so it
/// scores a moderate 150 that real magic of another format beats.
pub fn mpa(h: &[u8]) -> u8 {
    match after_id3(h) {
        Id3::Payload(rest) => mpa_chain(rest, true),
        Id3::Hidden => 150,
        Id3::Absent => mpa_chain(h, false),
    }
}

fn mpa_chain(h: &[u8], after_tag: bool) -> u8 {
    // Zero padding or junk sometimes precedes the first frame; tolerate a little.
    let scan = h.len().saturating_sub(4).min(2048);
    for start in 0..=scan {
        let Some(first) = MpaHeader::parse(h, start) else { continue };
        let mut chained = 1;
        let mut pos = start + first.frame_len;
        while chained < 4 {
            match MpaHeader::parse(h, pos) {
                Some(next) if next.consistent_with(&first) => {
                    chained += 1;
                    pos += next.frame_len;
                }
                Some(_) => break,
                // The next header lies beyond the header bytes: nothing more to verify.
                None if pos + 4 > h.len() => {
                    chained = chained.max(if start == 0 { 2 } else { 1 });
                    break;
                }
                None => break,
            }
        }
        let base = if first.layer == 3 { 230 } else { 210 };
        let score = match (start == 0, chained) {
            (true, n) if n >= 2 => Some(base),
            (true, _) if after_tag => Some(160),
            (false, n) if n >= 3 => Some(base - 30),
            _ => None,
        };
        if let Some(score) = score {
            return score;
        }
    }
    0
}

/// One MPEG audio frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MpaHeader {
    /// 1 (MPEG-1), 2 (MPEG-2) or 25 (MPEG-2.5).
    pub version: u8,
    pub layer: u8,
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
    pub frame_len: usize,
}

impl MpaHeader {
    const BITRATES_V1: [[u32; 15]; 3] = [
        [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448],
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384],
        [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
    ];
    const BITRATES_V2: [[u32; 15]; 2] = [
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];

    pub fn parse(h: &[u8], at: usize) -> Option<Self> {
        let b = h.get(at..at.checked_add(4)?)?;
        if b[0] != 0xFF || b[1] & 0xE0 != 0xE0 {
            return None;
        }
        let version = match (b[1] >> 3) & 0b11 {
            0b00 => 25,
            0b10 => 2,
            0b11 => 1,
            _ => return None,
        };
        let layer = match (b[1] >> 1) & 0b11 {
            0b01 => 3,
            0b10 => 2,
            0b11 => 1,
            _ => return None,
        };
        let bitrate_idx = (b[2] >> 4) as usize;
        let rate_idx = ((b[2] >> 2) & 0b11) as usize;
        // Free-format (0) and bad (15) bitrates, reserved rate and emphasis are rejected.
        if bitrate_idx == 0 || bitrate_idx == 15 || rate_idx == 3 || b[3] & 0b11 == 0b10 {
            return None;
        }
        let padding = ((b[2] >> 1) & 1) as u32;
        let bitrate_kbps = if version == 1 {
            Self::BITRATES_V1[(layer - 1) as usize][bitrate_idx]
        } else {
            Self::BITRATES_V2[usize::from(layer != 1)][bitrate_idx]
        };
        let sample_rate = [44100, 48000, 32000][rate_idx]
            / match version {
                1 => 1,
                2 => 2,
                _ => 4,
            };
        let bits = bitrate_kbps * 1000;
        let frame_len = match layer {
            1 => (12 * bits / sample_rate + padding) * 4,
            3 if version != 1 => 72 * bits / sample_rate + padding,
            _ => 144 * bits / sample_rate + padding,
        } as usize;
        (frame_len >= 4).then_some(MpaHeader { version, layer, bitrate_kbps, sample_rate, frame_len })
    }

    fn consistent_with(&self, other: &MpaHeader) -> bool {
        self.version == other.version && self.layer == other.layer && self.sample_rate == other.sample_rate
    }
}

pub fn adts(h: &[u8]) -> u8 {
    match after_id3(h) {
        Id3::Payload(rest) => adts_chain(rest),
        Id3::Hidden => 0,
        Id3::Absent => adts_chain(h),
    }
}

fn adts_chain(h: &[u8]) -> u8 {
    let Some(first) = AdtsHeader::parse(h, 0) else { return 0 };
    let mut chained = 1;
    let mut pos = first.frame_len;
    while chained < 4 {
        match AdtsHeader::parse(h, pos) {
            Some(next) if next.fixed == first.fixed => {
                chained += 1;
                pos += next.frame_len;
            }
            None if pos + 7 > h.len() => break,
            _ => return if chained >= 2 { 225 } else { 0 },
        }
    }
    match chained {
        n if n >= 2 => 230,
        _ => 170,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdtsHeader {
    /// Profile, sampling frequency index and channel configuration.
    fixed: (u8, u8, u8),
    frame_len: usize,
}

impl AdtsHeader {
    fn parse(h: &[u8], at: usize) -> Option<Self> {
        let b = h.get(at..at.checked_add(7)?)?;
        // Sync word 0xFFF and layer 00 (MPEG audio uses a non-zero layer, so the two never overlap).
        if b[0] != 0xFF || b[1] & 0xF6 != 0xF0 {
            return None;
        }
        let protection_absent = b[1] & 1 == 1;
        let profile = b[2] >> 6;
        let freq = (b[2] >> 2) & 0x0F;
        let channels = ((b[2] & 1) << 2) | (b[3] >> 6);
        if freq > 12 {
            return None;
        }
        let frame_len = (((b[3] & 0b11) as usize) << 11) | ((b[4] as usize) << 3) | ((b[5] as usize) >> 5);
        let header_len = if protection_absent { 7 } else { 9 };
        (frame_len > header_len).then_some(AdtsHeader { fixed: (profile, freq, channels), frame_len })
    }
}

/// MP4 audio. Audio brands (`M4A `, `M4B `, `M4P `) claim the file unless a video track is visible
/// in the header; generic brands (`isom`, `mp42`, …) only when the whole `moov` is visible and
/// holds sound tracks and no video. A generic file whose `moov` lies beyond the header gets a low
/// fallback score so the video codec takes it whenever it recognises it.
pub fn m4a(h: &[u8]) -> u8 {
    if h.len() < 16 || &h[4..8] != b"ftyp" {
        return 0;
    }
    let ftyp_len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
    if !(16..=h.len().min(512)).contains(&ftyp_len) {
        return 0;
    }
    let brands = std::iter::once(&h[8..12]).chain(h[16..ftyp_len].chunks_exact(4));
    let mut audio_brand = false;
    let mut video_brand = false;
    for (i, brand) in brands.enumerate() {
        match brand {
            b"M4A " | b"M4B " | b"M4P " | b"F4A " | b"F4B " => audio_brand = true,
            // Only the major brand decides "video-ish": compatible lists routinely include them.
            b"M4V " | b"M4VH" | b"M4VP" | b"qt  " | b"f4v " | b"avc1" | b"hvc1" | b"3gp4" | b"3gp5" | b"3gp6"
            | b"3g2a" | b"MSNV" | b"XAVC"
                if i == 0 =>
            {
                video_brand = true
            }
            _ => {}
        }
    }
    let tracks = scan_handlers(&h[ftyp_len..]);
    if tracks.video || video_brand {
        return 0;
    }
    if audio_brand {
        return 240;
    }
    if tracks.moov_complete && tracks.sound {
        return 220;
    }
    40
}

#[derive(Debug, Default, Clone, Copy)]
struct Handlers {
    sound: bool,
    video: bool,
    moov_complete: bool,
}

/// Walks top-level boxes and `moov/trak/mdia/hdlr` within the visible bytes.
fn scan_handlers(mut data: &[u8]) -> Handlers {
    let mut found = Handlers::default();
    while let Some((kind, body, total)) = next_box(data) {
        if kind == *b"moov" {
            found.moov_complete = body.len() + 8 <= total && total <= data.len();
            walk_moov(body, &mut found, 0);
        }
        if total > data.len() {
            break;
        }
        data = &data[total..];
    }
    found
}

fn walk_moov(mut data: &[u8], found: &mut Handlers, depth: u8) {
    if depth > 4 {
        return;
    }
    while let Some((kind, body, total)) = next_box(data) {
        match &kind {
            b"trak" | b"mdia" => walk_moov(body, found, depth + 1),
            b"hdlr" if body.len() >= 12 => match &body[8..12] {
                b"soun" => found.sound = true,
                b"vide" => found.video = true,
                _ => {}
            },
            _ => {}
        }
        if total > data.len() {
            break;
        }
        data = &data[total..];
    }
}

/// `(type, visible body, declared total size)`. A box that runs past the slice yields only its
/// visible part; a declared size of 0 extends to the end.
fn next_box(data: &[u8]) -> Option<([u8; 4], &[u8], usize)> {
    if data.len() < 8 {
        return None;
    }
    let size32 = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as u64;
    let kind = [data[4], data[5], data[6], data[7]];
    let (header, total) = match size32 {
        0 => (8, data.len() as u64),
        1 => {
            let large = u64::from_be_bytes(data.get(8..16)?.try_into().ok()?);
            (16, large)
        }
        n => (8, n),
    };
    if total < header as u64 {
        return None;
    }
    let total = usize::try_from(total).unwrap_or(usize::MAX);
    let body = &data[header.min(data.len())..total.min(data.len())];
    Some((kind, body, total))
}

/// Codec of an Ogg logical stream, from its first (BOS) packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OggCodec {
    Vorbis,
    Opus,
    Flac,
    Speex,
    Video,
    Other,
}

/// Codecs of the beginning-of-stream pages visible in the header; `None` if not Ogg.
pub fn ogg_streams(h: &[u8]) -> Option<Vec<OggCodec>> {
    let mut pos = 0;
    let mut streams = Vec::new();
    while let Some(page) = h.get(pos..pos + 27) {
        if &page[0..4] != b"OggS" || page[4] != 0 {
            break;
        }
        let bos = page[5] & 0x02 != 0;
        if !bos && !streams.is_empty() {
            break;
        }
        let segments = page[26] as usize;
        // A page cut off by the end of the header ends the scan; the pages before it still count.
        let Some(table) = h.get(pos + 27..pos + 27 + segments) else { break };
        let body_len: usize = table.iter().map(|&s| s as usize).sum();
        let body = &h[(pos + 27 + segments).min(h.len())..(pos + 27 + segments + body_len).min(h.len())];
        let codec = if body.starts_with(b"\x01vorbis") {
            OggCodec::Vorbis
        } else if body.starts_with(b"OpusHead") {
            OggCodec::Opus
        } else if body.starts_with(b"\x7FFLAC") {
            OggCodec::Flac
        } else if body.starts_with(b"Speex   ") {
            OggCodec::Speex
        } else if body.starts_with(b"\x80theora")
            || body.starts_with(b"BBCD\0")
            || body.starts_with(b"OVP80")
            || body.starts_with(b"\x80daala")
        {
            OggCodec::Video
        } else {
            OggCodec::Other
        };
        streams.push(codec);
        if !bos {
            break;
        }
        pos += 27 + segments + body_len;
    }
    (!streams.is_empty()).then_some(streams)
}

fn first_audio(streams: &[OggCodec]) -> Option<OggCodec> {
    if streams.contains(&OggCodec::Video) {
        return None;
    }
    streams.iter().copied().find(|c| !matches!(c, OggCodec::Other | OggCodec::Video))
}

/// Ogg Vorbis, Ogg FLAC and Speex.
pub fn ogg_audio(h: &[u8]) -> u8 {
    match ogg_streams(h).as_deref().map(first_audio) {
        Some(Some(OggCodec::Vorbis | OggCodec::Flac | OggCodec::Speex)) => 240,
        _ => 0,
    }
}

/// Ogg Opus.
pub fn opus(h: &[u8]) -> u8 {
    match ogg_streams(h).as_deref().map(first_audio) {
        Some(Some(OggCodec::Opus)) => 245,
        _ => 0,
    }
}

/// Result of skipping leading ID3v2 tags.
#[derive(Debug, PartialEq, Eq)]
enum Id3<'a> {
    Absent,
    /// Bytes after the tag(s).
    Payload(&'a [u8]),
    /// The tag extends past the header.
    Hidden,
}

fn after_id3(h: &[u8]) -> Id3<'_> {
    let mut rest = h;
    let mut tagged = false;
    for _ in 0..4 {
        match id3v2_len(rest) {
            Some(len) if len <= rest.len() => {
                rest = &rest[len..];
                tagged = true;
            }
            Some(_) => return Id3::Hidden,
            None => break,
        }
    }
    if tagged { Id3::Payload(rest) } else { Id3::Absent }
}

/// Total size of an ID3v2 tag at the start of `h` (header + body + optional footer).
pub fn id3v2_len(h: &[u8]) -> Option<usize> {
    let b = h.get(0..10)?;
    if &b[0..3] != b"ID3" || !(2..=4).contains(&b[3]) || b[4] == 0xFF || b[6..10].iter().any(|&x| x & 0x80 != 0) {
        return None;
    }
    let body = b[6..10].iter().fold(0usize, |acc, &x| (acc << 7) | x as usize);
    let footer = if b[3] == 4 && b[5] & 0x10 != 0 { 10 } else { 0 };
    Some(10 + body + footer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp3_frame() -> Vec<u8> {
        // MPEG-1 layer III, 128 kbps, 44.1 kHz, no padding: 417 bytes.
        let mut f = vec![0u8; 417];
        f[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        f
    }

    fn adts_frame(len: usize) -> Vec<u8> {
        let mut f = vec![0u8; len];
        // AAC-LC, 44.1 kHz (index 4), stereo, protection absent.
        f[0] = 0xFF;
        f[1] = 0xF1;
        f[2] = (1 << 6) | (4 << 2);
        f[3] = (2 << 6) | ((len >> 11) & 0b11) as u8;
        f[4] = ((len >> 3) & 0xFF) as u8;
        f[5] = (((len & 0b111) << 5) as u8) | 0x1F;
        f[6] = 0xFC;
        f
    }

    fn ogg_page(bos: bool, packet: &[u8]) -> Vec<u8> {
        let mut p = b"OggS\0".to_vec();
        p.push(if bos { 2 } else { 0 });
        p.extend_from_slice(&[0; 8 + 4 + 4 + 4]);
        p.push(1);
        p.push(packet.len() as u8);
        p.extend_from_slice(packet);
        p
    }

    fn mp4(brand: &[u8; 4], handlers: &[&[u8; 4]]) -> Vec<u8> {
        let mut ftyp = vec![0, 0, 0, 20];
        ftyp.extend_from_slice(b"ftyp");
        ftyp.extend_from_slice(brand);
        ftyp.extend_from_slice(&[0, 0, 0, 0]);
        ftyp.extend_from_slice(b"isom");
        let mut traks = Vec::new();
        for h in handlers {
            let mut hdlr = Vec::new();
            hdlr.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            hdlr.extend_from_slice(*h);
            hdlr.extend_from_slice(&[0; 13]);
            let hdlr = boxed(b"hdlr", &hdlr);
            let mdia = boxed(b"mdia", &hdlr);
            traks.extend(boxed(b"trak", &mdia));
        }
        [ftyp, boxed(b"moov", &traks), boxed(b"mdat", &[0; 32])].concat()
    }

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    #[test]
    fn wav_aiff_flac_magic() {
        assert_eq!(wav(b"RIFF\0\0\0\0WAVEfmt "), 250);
        assert_eq!(wav(b"RF64\xFF\xFF\xFF\xFFWAVEds64"), 250);
        assert_eq!(wav(b"RIFF\0\0\0\0AVI LIST"), 0);
        assert_eq!(wav(b"RIFF\0\0\0\0WEBPVP8 "), 0);
        assert_eq!(aiff(b"FORM\0\0\0\0AIFCFVER"), 250);
        assert_eq!(aiff(b"FORM\0\0\0\0ILBM"), 0);
        let flac_ok = [b"fLaC".as_slice(), &[0x80, 0, 0, 34]].concat();
        assert_eq!(flac(&flac_ok), 250);
        assert_eq!(flac(b"fLaC\x04\0\0\x22"), 0, "first block must be STREAMINFO");
        let tagged = [b"ID3\x03\0\0\0\0\0\x05".as_slice(), &[0; 5], &flac_ok].concat();
        assert_eq!(flac(&tagged), 220);
        assert_eq!(mpa(&tagged), 0);
    }

    #[test]
    fn mp3_frames_chain() {
        let two = [mp3_frame(), mp3_frame(), mp3_frame()].concat();
        assert_eq!(mpa(&two), 230);
        assert_eq!(MpaHeader::parse(&two, 0).unwrap().frame_len, 417);
        let tagged = [b"ID3\x04\0\0\0\0\0\x0A".as_slice(), &[0; 10], &two].concat();
        assert_eq!(mpa(&tagged), 230);
        // Tag larger than the header: moderate confidence only.
        assert_eq!(mpa(b"ID3\x03\0\0\0\x01\0\0"), 150);
        // A lone sync word followed by garbage is not MP3.
        let mut lone = mp3_frame();
        lone.extend_from_slice(&[0x12; 500]);
        assert_eq!(mpa(&lone), 0);
        // Junk before the stream needs three frames.
        let padded = [vec![0u8; 100], mp3_frame(), mp3_frame(), mp3_frame(), mp3_frame()].concat();
        assert_eq!(mpa(&padded), 200);
        assert_eq!(mpa(&[0xFF; 64]), 0);
    }

    #[test]
    fn adts_frames_chain() {
        let stream = [adts_frame(300), adts_frame(310), adts_frame(290)].concat();
        assert_eq!(adts(&stream), 230);
        assert_eq!(mpa(&stream), 0, "ADTS must not look like MPEG audio");
        assert_eq!(adts(&[mp3_frame(), mp3_frame()].concat()), 0);
        let mut bad = adts_frame(300);
        bad[2] = (1 << 6) | (14 << 2);
        assert_eq!(adts(&bad), 0);
    }

    #[test]
    fn mp4_audio_vs_video() {
        assert_eq!(m4a(&mp4(b"M4A ", &[b"soun"])), 240);
        assert_eq!(m4a(&mp4(b"M4A ", &[b"soun", b"vide"])), 0);
        assert_eq!(m4a(&mp4(b"isom", &[b"soun"])), 220);
        assert_eq!(m4a(&mp4(b"mp42", &[b"vide", b"soun"])), 0);
        assert_eq!(m4a(&mp4(b"qt  ", &[b"soun"])), 0);
        assert_eq!(m4a(&mp4(b"M4V ", &[])), 0);
        // Generic brand, moov not visible: weak fallback only.
        let mut late = mp4(b"isom", &[]);
        late.truncate(20);
        late.extend(boxed(b"mdat", &[0; 64]));
        assert_eq!(m4a(&late), 40);
        assert_eq!(m4a(b"\0\0\0\x08ftyp"), 0);
        assert_eq!(m4a(b"\xFF\xFF\xFF\xFFftypM4A \0\0\0\0"), 0);
    }

    #[test]
    fn ogg_codecs() {
        let vorbis = ogg_page(true, b"\x01vorbis\0\0\0\0\x02");
        let opus_page = ogg_page(true, b"OpusHead\x01\x02");
        let theora = ogg_page(true, b"\x80theora");
        assert_eq!(ogg_audio(&vorbis), 240);
        assert_eq!(opus(&vorbis), 0);
        assert_eq!(opus(&opus_page), 245);
        assert_eq!(ogg_audio(&opus_page), 0);
        assert_eq!(ogg_audio(&[theora.clone(), vorbis.clone()].concat()), 0);
        assert_eq!(opus(&[theora, opus_page.clone()].concat()), 0);
        assert_eq!(ogg_audio(&ogg_page(true, b"\x7FFLAC\x01\x00")), 240);
        assert_eq!(container(&opus_page), Some(Container::Ogg));
        assert_eq!(ogg_audio(b"OggS"), 0);
        // A second page cut off inside its segment table still leaves the first stream.
        let mut cut = [vorbis.clone(), ogg_page(true, b"\x80theora")].concat();
        cut.truncate(vorbis.len() + 27);
        cut[vorbis.len() + 26] = 200;
        assert_eq!(ogg_streams(&cut), Some(vec![OggCodec::Vorbis]));
        assert_eq!(ogg_audio(&cut), 240);
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for len in 0..600 {
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for prefix in [&b""[..], b"ID3\x03\0\0", b"OggS\0\x02", b"\0\0\0\x20ftypM4A ", b"\xFF\xFB", b"\xFF\xF1"] {
                let h = [prefix, &bytes].concat();
                let _ = (wav(&h), aiff(&h), flac(&h), mpa(&h), adts(&h), m4a(&h), ogg_audio(&h), opus(&h));
                let _ = container(&h);
            }
        }
    }
}
