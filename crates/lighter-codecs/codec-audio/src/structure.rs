//! Structural pre-validation of the container before an in-process parser sees it.
//!
//! Symphonia is memory-safe but sizes some buffers from declared chunk, atom and table lengths,
//! so a hostile header could ask for gigabytes. This walk checks every declared size against the
//! bytes that actually exist (seeking, never reading payloads) and also collects the facts the
//! policy needs that Symphonia does not expose: MP4 handler types and DRM sample entries, and the
//! size of leading ID3v2 and trailing ID3v1/APEv2/Lyrics3 tags. Anything inconsistent sends
//! analysis to the sandboxed ffprobe.

use std::io::{self, Read, Seek, SeekFrom};

use crate::sniff::{self, Container};

/// Upper bound on boxes/chunks walked; real files have a few hundred.
const MAX_ITEMS: usize = 200_000;
const MAX_DEPTH: u8 = 12;

/// What the walk learned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Structure {
    /// Bytes taken by leading ID3v2 tags.
    pub id3_len: u64,
    /// Bytes taken by tags appended after the audio (ID3v1, APEv2, Lyrics3v2).
    pub trailing_len: u64,
    pub mp4: Option<Mp4Info>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mp4Info {
    pub sound_tracks: u32,
    pub video_tracks: u32,
    /// FairPlay or CENC-protected sample entries.
    pub protected: bool,
}

/// Validates `src` (of `len` bytes) as `container`. `Err` carries why the structure is unsafe to
/// hand to an in-process parser.
pub fn validate<R: Read + Seek>(container: Container, src: &mut R, len: u64) -> Result<Structure, String> {
    let mut structure = Structure::default();
    let result = match container {
        Container::Wav => riff(src, len, false),
        Container::Aiff => riff(src, len, true),
        Container::Flac => {
            structure.id3_len = id3_prefix(src, len)?;
            structure.trailing_len = trailing_tags(src, structure.id3_len, len);
            flac_blocks(src, len, structure.id3_len)
        }
        Container::Mpa | Container::Adts => {
            structure.id3_len = id3_prefix(src, len)?;
            structure.trailing_len = trailing_tags(src, structure.id3_len, len);
            Ok(())
        }
        Container::Mp4 => {
            let mut info = Mp4Info::default();
            let mut walker = Mp4Walker { src, items: 0, info: &mut info };
            let r = walker.walk(0, len, 0, Parent::Root);
            structure.mp4 = Some(info);
            r
        }
        Container::Ogg => Ok(()),
    };
    result.map(|()| structure)
}

fn read_at<R: Read + Seek>(src: &mut R, pos: u64, buf: &mut [u8]) -> Result<(), String> {
    src.seek(SeekFrom::Start(pos)).and_then(|_| src.read_exact(buf)).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => format!("structure truncated at byte {pos}"),
        _ => format!("cannot read structure at byte {pos}: {e}"),
    })
}

/// Bytes taken by the ID3v2 tags at the start of `src` (several may be stacked).
pub fn id3_prefix<R: Read + Seek>(src: &mut R, len: u64) -> Result<u64, String> {
    let mut pos = 0u64;
    for _ in 0..4 {
        let mut header = [0u8; 10];
        if pos + 10 > len || read_at(src, pos, &mut header).is_err() {
            break;
        }
        match sniff::id3v2_len(&header) {
            Some(tag) if pos + tag as u64 <= len => pos += tag as u64,
            Some(tag) => return Err(format!("ID3v2 tag claims {tag} bytes but the file has {}", len - pos)),
            None => break,
        }
    }
    Ok(pos)
}

/// Bytes taken by tags appended after the audio of an elementary stream (`start..len`): ID3v1
/// (plus its `TAG+` extension), APEv2/APEv1 and Lyrics3v2, in any stacking order. Taggers add
/// these to FLAC files too, where FFmpeg's FLAC decoder reports them as a damaged frame.
pub fn trailing_tags<R: Read + Seek>(src: &mut R, start: u64, len: u64) -> u64 {
    let mut end = len;
    let mut probe = |pos: u64, buf: &mut [u8]| read_at(src, pos, buf).is_ok();
    for _ in 0..4 {
        let avail = end.saturating_sub(start);
        let mut magic = [0u8; 9];
        if avail >= 128 && probe(end - 128, &mut magic[..3]) && &magic[..3] == b"TAG" {
            end -= 128;
            if end - start >= 227 && probe(end - 227, &mut magic[..4]) && &magic[..4] == b"TAG+" {
                end -= 227;
            }
            continue;
        }
        let mut footer = [0u8; 32];
        let ape_version = |f: &[u8; 32]| u32::from_le_bytes([f[8], f[9], f[10], f[11]]);
        if avail >= 32
            && probe(end - 32, &mut footer)
            && &footer[..8] == b"APETAGEX"
            && matches!(ape_version(&footer), 1000 | 2000)
        {
            let size = u64::from(u32::from_le_bytes([footer[12], footer[13], footer[14], footer[15]]));
            let flags = u32::from_le_bytes([footer[20], footer[21], footer[22], footer[23]]);
            let total = size + if flags & (1 << 31) != 0 { 32 } else { 0 };
            if (32..=avail).contains(&total) {
                end -= total;
                continue;
            }
            break;
        }
        if avail >= 26 && probe(end - 15, &mut footer[..15]) && &footer[6..15] == b"LYRICS200" {
            let digits = &footer[..6];
            let size =
                digits.iter().try_fold(0u64, |acc, &d| d.is_ascii_digit().then(|| acc * 10 + u64::from(d - b'0')));
            if let Some(total) = size.map(|s| s + 15).filter(|&t| t <= avail)
                && probe(end - total, &mut magic[..9])
                && &magic[..9] == b"LYRICSBEG"
            {
                end -= total;
                continue;
            }
        }
        break;
    }
    len - end
}

/// RIFF/RF64 (little-endian) or AIFF (`FORM`, big-endian) chunk walk.
fn riff<R: Read + Seek>(src: &mut R, len: u64, big_endian: bool) -> Result<(), String> {
    let mut magic = [0u8; 4];
    read_at(src, 0, &mut magic)?;
    if &magic == b"RF64" || &magic == b"BW64" {
        // 64-bit sizes live in `ds64`; Symphonia does not open these, ffprobe analyses them.
        return Ok(());
    }
    walk_chunks(src, 12, len, big_endian, 0, &mut 0)
}

/// `items` counts chunks across every nesting level, so nested `LIST`s cannot multiply the work.
fn walk_chunks<R: Read + Seek>(
    src: &mut R,
    start: u64,
    end: u64,
    big_endian: bool,
    depth: u8,
    items: &mut usize,
) -> Result<(), String> {
    let mut pos = start;
    while pos + 8 <= end {
        *items += 1;
        if *items > MAX_ITEMS || depth > MAX_DEPTH {
            return Err("too many chunks".into());
        }
        let mut header = [0u8; 8];
        read_at(src, pos, &mut header)?;
        let id = [header[0], header[1], header[2], header[3]];
        let raw = [header[4], header[5], header[6], header[7]];
        let size = if big_endian { u32::from_be_bytes(raw) } else { u32::from_le_bytes(raw) } as u64;
        let body = pos + 8;
        let remaining = end - body;
        if size > remaining {
            // A sample chunk cut short by a truncated download is still readable up to the cut.
            if matches!(&id, b"data" | b"SSND") {
                return Ok(());
            }
            return Err(format!("chunk {:?} claims {size} bytes but {remaining} remain", String::from_utf8_lossy(&id)));
        }
        if &id == b"LIST" && size >= 4 {
            walk_chunks(src, body + 4, body + size, big_endian, depth + 1, items)?;
        }
        pos = body + size + (size & 1);
    }
    Ok(())
}

fn flac_blocks<R: Read + Seek>(src: &mut R, len: u64, start: u64) -> Result<(), String> {
    let mut pos = start + 4;
    for _ in 0..4096 {
        let mut header = [0u8; 4];
        read_at(src, pos, &mut header)?;
        let size = u32::from_be_bytes([0, header[1], header[2], header[3]]) as u64;
        if pos + 4 + size > len {
            return Err(format!("FLAC metadata block claims {size} bytes past the end of the file"));
        }
        pos += 4 + size;
        if header[0] & 0x80 != 0 {
            return Ok(());
        }
    }
    Err("too many FLAC metadata blocks".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parent {
    Root,
    Trak,
    Other,
}

struct Mp4Walker<'a, R> {
    src: &'a mut R,
    items: usize,
    info: &'a mut Mp4Info,
}

impl<R: Read + Seek> Mp4Walker<'_, R> {
    fn walk(&mut self, start: u64, end: u64, depth: u8, parent: Parent) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("MP4 boxes nested too deeply".into());
        }
        let mut pos = start;
        while pos + 8 <= end {
            self.items += 1;
            if self.items > MAX_ITEMS {
                return Err("too many MP4 boxes".into());
            }
            let mut header = [0u8; 16];
            let avail = (end - pos).min(16) as usize;
            read_at(self.src, pos, &mut header[..avail])?;
            let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
            let kind = [header[4], header[5], header[6], header[7]];
            let (header_len, size) = match size32 {
                0 => (8, end - pos),
                1 if avail >= 16 => (16, u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"))),
                1 => return Err("truncated 64-bit box size".into()),
                n => (8, n),
            };
            if size < header_len || size > end - pos {
                // A cut-off media payload at the top level is tolerated (truncated download).
                if parent == Parent::Root && &kind == b"mdat" && size >= header_len {
                    return Ok(());
                }
                return Err(format!(
                    "box {:?} claims {size} bytes but {} remain",
                    String::from_utf8_lossy(&kind),
                    end - pos
                ));
            }
            let body = pos + header_len;
            let body_end = pos + size;
            self.inspect(&kind, body, body_end, depth, parent)?;
            pos = body_end;
        }
        Ok(())
    }

    fn inspect(&mut self, kind: &[u8; 4], body: u64, end: u64, depth: u8, parent: Parent) -> Result<(), String> {
        let len = end - body;
        match kind {
            b"moov" | b"mdia" | b"minf" | b"stbl" | b"udta" | b"edts" | b"dinf" | b"mvex" | b"moof" | b"traf"
            | b"ilst" => self.walk(body, end, depth + 1, Parent::Other),
            b"trak" => self.walk(body, end, depth + 1, Parent::Trak),
            b"meta" if len >= 8 => {
                // ISO `meta` is a full box (4 bytes of version/flags); QuickTime's is a plain
                // container whose first child is `hdlr`.
                let mut h = [0u8; 8];
                read_at(self.src, body, &mut h)?;
                let skip = if &h[4..8] == b"hdlr" { 0 } else { 4 };
                self.walk(body + skip, end, depth + 1, Parent::Other)
            }
            b"hdlr" if len >= 12 && parent != Parent::Root => {
                let mut h = [0u8; 12];
                read_at(self.src, body, &mut h)?;
                match &h[8..12] {
                    b"soun" => self.info.sound_tracks += 1,
                    b"vide" => self.info.video_tracks += 1,
                    _ => {}
                }
                Ok(())
            }
            b"stsd" if len >= 8 => {
                let mut h = [0u8; 8];
                read_at(self.src, body, &mut h)?;
                let count = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as u64;
                if count.saturating_mul(8) > len - 8 {
                    return Err(format!("stsd claims {count} entries in {len} bytes"));
                }
                self.sample_entries(body + 8, end)
            }
            b"stsz" => self.table(kind, body, len, |h| match u32::from_be_bytes([h[4], h[5], h[6], h[7]]) {
                0 => (12, u32::from_be_bytes([h[8], h[9], h[10], h[11]]) as u64, 4),
                _ => (12, 0, 0),
            }),
            b"stz2" => self.table(kind, body, len, |h| {
                let bits = u64::from(h[7]);
                let count = u32::from_be_bytes([h[8], h[9], h[10], h[11]]) as u64;
                (12, (count * bits).div_ceil(8), 1)
            }),
            b"stco" | b"stss" => self.table(kind, body, len, |h| (8, count_at(h), 4)),
            b"co64" | b"stts" | b"ctts" => self.table(kind, body, len, |h| (8, count_at(h), 8)),
            b"stsc" => self.table(kind, body, len, |h| (8, count_at(h), 12)),
            b"elst" => self.table(kind, body, len, |h| (8, count_at(h), if h[0] == 1 { 20 } else { 12 })),
            _ => Ok(()),
        }
    }

    /// Checks `fixed + count * entry ≤ len` for a full box table, reading only its header.
    fn table(
        &mut self,
        kind: &[u8; 4],
        body: u64,
        len: u64,
        layout: impl Fn(&[u8; 12]) -> (u64, u64, u64),
    ) -> Result<(), String> {
        let mut h = [0u8; 12];
        let avail = len.min(12) as usize;
        read_at(self.src, body, &mut h[..avail])?;
        let (fixed, count, entry) = layout(&h);
        if fixed > len || count.saturating_mul(entry) > len - fixed {
            return Err(format!("{} table claims {count} entries in {len} bytes", String::from_utf8_lossy(kind)));
        }
        Ok(())
    }

    fn sample_entries(&mut self, mut pos: u64, end: u64) -> Result<(), String> {
        while pos + 8 <= end {
            let mut h = [0u8; 8];
            read_at(self.src, pos, &mut h)?;
            let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
            if size < 8 || size > end - pos {
                return Err("sample entry overruns stsd".into());
            }
            if matches!(&h[4..8], b"drms" | b"drmi" | b"enca" | b"encv" | b"encs") {
                self.info.protected = true;
            }
            pos += size;
        }
        Ok(())
    }
}

fn count_at(h: &[u8; 12]) -> u64 {
    u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    fn check(container: Container, bytes: &[u8]) -> Result<Structure, String> {
        validate(container, &mut Cursor::new(bytes), bytes.len() as u64)
    }

    #[test]
    fn riff_sizes() {
        let mut wav = b"RIFF\0\0\0\0WAVE".to_vec();
        wav.extend_from_slice(b"fmt \x10\0\0\0");
        wav.extend_from_slice(&[0; 16]);
        wav.extend_from_slice(b"LIST\x0c\0\0\0INFOINAM\x00\0\0\0");
        wav.extend_from_slice(b"data\xff\xff\xff\x7f");
        wav.extend_from_slice(&[0; 32]);
        assert!(check(Container::Wav, &wav).is_ok(), "truncated data chunk is tolerated");

        let mut hostile = b"RIFF\0\0\0\0WAVE".to_vec();
        hostile.extend_from_slice(b"LIST\x04\0\0\0INFO");
        hostile.extend_from_slice(b"bext\xff\xff\xff\xff");
        assert!(check(Container::Wav, &hostile).unwrap_err().contains("bext"));

        let mut nested = b"RIFF\0\0\0\0WAVE".to_vec();
        nested.extend_from_slice(b"LIST\x10\0\0\0INFOINAM\xff\xff\0\0");
        assert!(check(Container::Wav, &nested).is_err());

        let mut aiff = b"FORM\0\0\0\0AIFF".to_vec();
        aiff.extend_from_slice(b"COMM\0\0\0\x12");
        aiff.extend_from_slice(&[0; 18]);
        aiff.extend_from_slice(b"SSND\x7f\0\0\0");
        assert!(check(Container::Aiff, &aiff).is_ok());
        aiff.splice(16..20, *b"\x7f\0\0\0");
        assert!(check(Container::Aiff, &aiff).is_err());
    }

    #[test]
    fn flac_blocks_and_id3() {
        let mut flac = b"ID3\x03\0\0\0\0\0\x02\0\0fLaC".to_vec();
        flac.extend_from_slice(&[0, 0, 0, 34]);
        flac.extend_from_slice(&[0; 34]);
        flac.extend_from_slice(&[0x86, 0, 0, 4, 1, 2, 3, 4]);
        let s = check(Container::Flac, &flac).unwrap();
        assert_eq!(s.id3_len, 12);
        let mut hostile = b"fLaC".to_vec();
        hostile.extend_from_slice(&[0x86, 0xff, 0xff, 0xff]);
        assert!(check(Container::Flac, &hostile).is_err());
        assert!(check(Container::Mpa, b"ID3\x03\0\0\x7f\x7f\x7f\x7f\xff\xfb").is_err());
    }

    #[test]
    fn trailing_tags_are_measured() {
        let measure = |bytes: &[u8], start: u64| trailing_tags(&mut Cursor::new(bytes), start, bytes.len() as u64);
        let audio = vec![0x55u8; 1000];
        let mut id3v1 = b"TAG".to_vec();
        id3v1.resize(128, b' ');
        let mut ape_body = b"\0\0\0\0\0\0\0\0Title\0x".to_vec();
        ape_body.resize(30, 0);
        // Header and footer share a layout; bit 31 says the tag has a header, bit 29 marks it.
        let ape_block = |flags: u32| {
            let mut f = b"APETAGEX".to_vec();
            f.extend_from_slice(&2000u32.to_le_bytes());
            f.extend_from_slice(&(ape_body.len() as u32 + 32).to_le_bytes());
            f.extend_from_slice(&1u32.to_le_bytes());
            f.extend_from_slice(&flags.to_le_bytes());
            f.extend_from_slice(&[0; 8]);
            f
        };
        let ape = [ape_block(1 << 31 | 1 << 29), ape_body.clone(), ape_block(1 << 31)].concat();
        let ape_no_header = [ape_body.clone(), ape_block(0)].concat();
        let lyrics = {
            let body = b"LYRICSBEGIND00002110";
            [&body[..], format!("{:06}", body.len()).as_bytes(), b"LYRICS200"].concat()
        };

        assert_eq!(measure(&audio, 0), 0);
        assert_eq!(measure(&[&audio[..], &id3v1].concat(), 0), 128);
        assert_eq!(measure(&[&audio[..], &ape, &id3v1].concat(), 0), (ape.len() + 128) as u64);
        assert_eq!(measure(&[&audio[..], &ape_no_header].concat(), 0), ape_no_header.len() as u64);
        assert_eq!(measure(&[&audio[..], &lyrics, &id3v1].concat(), 0), (lyrics.len() + 128) as u64);
        // Tags inside the leading ID3v2 region, or larger than the file, are not trailing tags.
        assert_eq!(measure(&id3v1, 1), 0);
        let mut huge = ape_block(0);
        huge[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(measure(&[&audio[..], &huge].concat(), 0), 0);
        let mut unknown_version = ape_block(0);
        unknown_version[8..12].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(measure(&[&audio[..], &ape_body, &unknown_version].concat(), 0), 0);

        let flac = [b"fLaC".as_slice(), &[0x80, 0, 0, 34], &[0; 34], &audio, &id3v1].concat();
        assert_eq!(check(Container::Flac, &flac).unwrap().trailing_len, 128);
        assert_eq!(check(Container::Wav, b"RIFF\0\0\0\0WAVE").unwrap().trailing_len, 0);
    }

    #[test]
    fn mp4_tables_handlers_and_drm() {
        let hdlr = |t: &[u8; 4]| boxed(b"hdlr", &[&[0u8; 8][..], t, &[0; 12]].concat());
        let stsz_ok = boxed(b"stsz", &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 9, 0, 0, 0, 9]);
        let stsd = boxed(b"stsd", &[&[0u8, 0, 0, 0, 0, 0, 0, 1][..], &boxed(b"drms", &[0; 28])].concat());
        let stbl = boxed(b"stbl", &[stsd, stsz_ok].concat());
        let minf = boxed(b"minf", &stbl);
        let mdia = boxed(b"mdia", &[hdlr(b"soun"), minf].concat());
        let trak = boxed(b"trak", &mdia);
        let moov = boxed(b"moov", &trak);
        let file = [boxed(b"ftyp", b"M4A \0\0\0\0"), moov.clone(), boxed(b"mdat", &[0; 18])].concat();
        let info = check(Container::Mp4, &file).unwrap().mp4.unwrap();
        assert_eq!(info, Mp4Info { sound_tracks: 1, video_tracks: 0, protected: true });

        let stsz_bad = boxed(b"stsz", &[0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 0]);
        let bad = [
            boxed(b"ftyp", b"M4A \0\0\0\0"),
            boxed(b"moov", &boxed(b"trak", &boxed(b"mdia", &boxed(b"minf", &boxed(b"stbl", &stsz_bad))))),
        ]
        .concat();
        assert!(check(Container::Mp4, &bad).unwrap_err().contains("stsz"));

        let overrun = [boxed(b"ftyp", b"M4A \0\0\0\0"), b"\x7f\0\0\0moov".to_vec()].concat();
        assert!(check(Container::Mp4, &overrun).is_err());
        let cut_mdat = [boxed(b"ftyp", b"M4A \0\0\0\0"), moov, b"\x7f\0\0\0mdat".to_vec()].concat();
        assert!(check(Container::Mp4, &cut_mdat).is_ok());
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        for len in 0..400 {
            let mut bytes: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for c in [Container::Wav, Container::Aiff, Container::Flac, Container::Mpa, Container::Mp4] {
                let _ = check(c, &bytes);
            }
            if bytes.len() > 8 {
                bytes[4..8].copy_from_slice(b"moov");
                let _ = check(Container::Mp4, &bytes);
            }
        }
    }
}
