//! Tags the codec carries across deliberately: ReplayGain / R128 loudness and cover art.
//!
//! Decision: METADATA = Strip removes titles, comments, cover art and encoder tags but keeps
//! ReplayGain/R128 loudness tags. They change how loud the file plays (the audio analogue of an
//! ICC profile, which images keep for the same reason), are a few bytes, and identify no one.
//! Opus output carries them as `R128_*` (RFC 7845 §5.2.1) instead of `REPLAYGAIN_*`. Chapters
//! (with their titles) stay too: they are an audiobook's or podcast's navigation, not a
//! description of it, and dropping them would break the file's use.

use std::ffi::OsString;
use std::fmt::Write as _;

use base64::Engine as _;

/// ReplayGain 2.0 references −18 LUFS, R128 (Opus) −23 LUFS.
const R128_OFFSET_DB: f64 = 5.0;

/// Loudness tags, always held in ReplayGain dB.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Gains {
    pub track_gain_db: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_gain_db: Option<f64>,
    pub album_peak: Option<f64>,
}

impl Gains {
    pub fn is_empty(&self) -> bool {
        *self == Gains::default()
    }

    /// Absorb one tag (key compared case-insensitively). Unrelated keys are ignored.
    pub fn absorb(&mut self, key: &str, value: &str) {
        let key = key.trim().to_ascii_uppercase();
        let key = key.strip_prefix("----:COM.APPLE.ITUNES:").unwrap_or(&key);
        match key {
            "REPLAYGAIN_TRACK_GAIN" => self.track_gain_db = self.track_gain_db.or(parse_db(value)),
            "REPLAYGAIN_ALBUM_GAIN" => self.album_gain_db = self.album_gain_db.or(parse_db(value)),
            "REPLAYGAIN_TRACK_PEAK" => self.track_peak = self.track_peak.or(parse_peak(value)),
            "REPLAYGAIN_ALBUM_PEAK" => self.album_peak = self.album_peak.or(parse_peak(value)),
            // Explicit ReplayGain wins over a converted R128 value when both are present.
            "R128_TRACK_GAIN" => {
                if self.track_gain_db.is_none() {
                    self.track_gain_db = parse_q78(value).map(|db| db + R128_OFFSET_DB);
                }
            }
            "R128_ALBUM_GAIN" => {
                if self.album_gain_db.is_none() {
                    self.album_gain_db = parse_q78(value).map(|db| db + R128_OFFSET_DB);
                }
            }
            _ => {}
        }
    }

    /// `(key, value)` pairs in the convention of the output format.
    pub fn tags(&self, opus: bool) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if opus {
            let q78 = |db: f64| ((db - R128_OFFSET_DB) * 256.0).round().clamp(i16::MIN as f64, i16::MAX as f64) as i16;
            if let Some(db) = self.track_gain_db {
                out.push(("R128_TRACK_GAIN", q78(db).to_string()));
            }
            if let Some(db) = self.album_gain_db {
                out.push(("R128_ALBUM_GAIN", q78(db).to_string()));
            }
        } else {
            if let Some(db) = self.track_gain_db {
                out.push(("REPLAYGAIN_TRACK_GAIN", format!("{db:+.2} dB")));
            }
            if let Some(p) = self.track_peak {
                out.push(("REPLAYGAIN_TRACK_PEAK", format!("{p:.6}")));
            }
            if let Some(db) = self.album_gain_db {
                out.push(("REPLAYGAIN_ALBUM_GAIN", format!("{db:+.2} dB")));
            }
            if let Some(p) = self.album_peak {
                out.push(("REPLAYGAIN_ALBUM_PEAK", format!("{p:.6}")));
            }
        }
        out
    }

    /// Keys of the other convention, removed when converting so a file never carries both.
    pub fn foreign_keys(opus: bool) -> &'static [&'static str] {
        if opus {
            &["REPLAYGAIN_TRACK_GAIN", "REPLAYGAIN_TRACK_PEAK", "REPLAYGAIN_ALBUM_GAIN", "REPLAYGAIN_ALBUM_PEAK"]
        } else {
            &["R128_TRACK_GAIN", "R128_ALBUM_GAIN"]
        }
    }
}

fn parse_db(value: &str) -> Option<f64> {
    let v = value.trim();
    let v = v.strip_suffix("dB").or_else(|| v.strip_suffix("db")).or_else(|| v.strip_suffix("DB")).unwrap_or(v);
    let db: f64 = v.trim().replace('\u{2212}', "-").parse().ok()?;
    (db.is_finite() && (-64.0..=64.0).contains(&db)).then_some(db)
}

fn parse_peak(value: &str) -> Option<f64> {
    let peak: f64 = value.trim().parse().ok()?;
    (peak.is_finite() && (0.0..=16.0).contains(&peak)).then_some(peak)
}

fn parse_q78(value: &str) -> Option<f64> {
    let q: i32 = value.trim().parse().ok()?;
    i16::try_from(q).ok().map(|q| f64::from(q) / 256.0)
}

/// An embedded picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cover {
    /// MIME type (`image/jpeg`); empty when unknown.
    pub mime: String,
    /// The image bytes when the in-process parser read them.
    pub data: Option<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// ID3/FLAC picture type (3 = front cover).
    pub picture_type: u32,
}

impl Cover {
    pub fn len(&self) -> u64 {
        self.data.as_ref().map_or(0, |d| d.len() as u64)
    }

    /// Only JPEG and PNG can be stored as an MP4 `covr` atom.
    pub fn fits_mp4(&self) -> bool {
        matches!(self.mime.as_str(), "image/jpeg" | "image/jpg" | "image/png")
    }
}

/// MIME type from an FFmpeg picture codec name.
pub fn mime_for_codec(codec: &str) -> &'static str {
    match codec {
        "mjpeg" | "jpeg" | "jpegls" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "tiff" => "image/tiff",
        _ => "",
    }
}

/// MIME type from an image's magic bytes.
pub fn sniff_image_mime(data: &[u8]) -> &'static str {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(b"GIF8") {
        "image/gif"
    } else if data.starts_with(b"BM") {
        "image/bmp"
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else {
        ""
    }
}

/// The largest picture a FLAC `METADATA_BLOCK_PICTURE` can hold (24-bit block length).
const MAX_PICTURE_BLOCK: usize = (1 << 24) - 1;

/// FLAC picture block (the payload of Ogg's `METADATA_BLOCK_PICTURE` comment), base64-encoded.
pub fn picture_block_base64(cover: &Cover) -> Option<String> {
    let data = cover.data.as_ref()?;
    let mime = if cover.mime.is_empty() { sniff_image_mime(data) } else { cover.mime.as_str() };
    let mut block = Vec::with_capacity(data.len() + 32 + mime.len());
    for v in [cover.picture_type, mime.len() as u32] {
        block.extend_from_slice(&v.to_be_bytes());
    }
    block.extend_from_slice(mime.as_bytes());
    // Empty description, then width, height, depth, palette size and the data length.
    for v in [0, cover.width, cover.height, cover.depth, 0, u32::try_from(data.len()).ok()?] {
        block.extend_from_slice(&v.to_be_bytes());
    }
    block.extend_from_slice(data);
    (block.len() <= MAX_PICTURE_BLOCK).then(|| base64::engine::general_purpose::STANDARD.encode(block))
}

/// An `;FFMETADATA1` document with global `key=value` pairs (FFmpeg escapes `=`, `;`, `#`, `\`
/// and newlines with a backslash).
pub fn ffmetadata(pairs: &[(&str, &str)]) -> String {
    let mut out = String::from(";FFMETADATA1\n");
    for (k, v) in pairs {
        escape_into(&mut out, k);
        out.push('=');
        escape_into(&mut out, v);
        out.push('\n');
    }
    out
}

fn escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        if matches!(c, '=' | ';' | '#' | '\\' | '\n') {
            out.push('\\');
        }
        out.push(c);
    }
}

/// `-metadata[:s:a:0] KEY=VALUE` arguments setting (or with an empty value, deleting) a tag at
/// both the global and the first-audio-stream level, so it lands whichever level the muxer reads.
pub fn set_tag_args(key: &str, value: &str) -> [OsString; 4] {
    let mut kv = String::with_capacity(key.len() + value.len() + 1);
    let _ = write!(kv, "{key}={value}");
    ["-metadata".into(), kv.clone().into(), "-metadata:s:a:0".into(), kv.into()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaygain_parsing_and_conversion() {
        let mut g = Gains::default();
        g.absorb("replaygain_track_gain", "-6.50 dB");
        g.absorb("REPLAYGAIN_TRACK_PEAK", "0.988553");
        g.absorb("R128_ALBUM_GAIN", "-512");
        g.absorb("TITLE", "x");
        assert_eq!(g.track_gain_db, Some(-6.5));
        assert_eq!(g.album_gain_db, Some(3.0));
        assert_eq!(
            g.tags(true),
            vec![("R128_TRACK_GAIN", "-2944".to_string()), ("R128_ALBUM_GAIN", "-512".to_string())]
        );
        let plain = g.tags(false);
        assert_eq!(plain[0], ("REPLAYGAIN_TRACK_GAIN", "-6.50 dB".to_string()));
        assert_eq!(plain[1], ("REPLAYGAIN_TRACK_PEAK", "0.988553".to_string()));
        assert_eq!(plain[2], ("REPLAYGAIN_ALBUM_GAIN", "+3.00 dB".to_string()));

        let mut itunes = Gains::default();
        itunes.absorb("----:com.apple.iTunes:replaygain_track_gain", "+1.25 dB");
        assert_eq!(itunes.track_gain_db, Some(1.25));

        let mut junk = Gains::default();
        for v in ["", "loud", "NaN dB", "1e9 dB", "99999999999"] {
            junk.absorb("REPLAYGAIN_TRACK_GAIN", v);
            junk.absorb("R128_TRACK_GAIN", v);
            junk.absorb("REPLAYGAIN_TRACK_PEAK", v);
        }
        assert!(junk.is_empty());
    }

    #[test]
    fn picture_block_layout() {
        let cover = Cover {
            mime: String::new(),
            data: Some(vec![0xFF, 0xD8, 0xFF, 0xE0]),
            width: 300,
            height: 200,
            depth: 24,
            picture_type: 3,
        };
        let b64 = picture_block_base64(&cover).unwrap();
        let raw = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        assert_eq!(&raw[0..4], &3u32.to_be_bytes());
        assert_eq!(&raw[4..8], &10u32.to_be_bytes());
        assert_eq!(&raw[8..18], b"image/jpeg");
        assert_eq!(&raw[22..26], &300u32.to_be_bytes());
        assert_eq!(&raw[38..42], &4u32.to_be_bytes());
        assert_eq!(&raw[42..], &[0xFF, 0xD8, 0xFF, 0xE0]);
        assert!(picture_block_base64(&Cover { data: None, ..cover }).is_none());
    }

    #[test]
    fn ffmetadata_escaping() {
        let doc = ffmetadata(&[("METADATA_BLOCK_PICTURE", "ab=c;d#e\\f\ng")]);
        assert_eq!(doc, ";FFMETADATA1\nMETADATA_BLOCK_PICTURE=ab\\=c\\;d\\#e\\\\f\\\ng\n");
    }

    #[test]
    fn mime_detection() {
        assert_eq!(sniff_image_mime(b"\x89PNG\r\n\x1a\n...."), "image/png");
        assert_eq!(sniff_image_mime(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(sniff_image_mime(b"??"), "");
        assert_eq!(mime_for_codec("mjpeg"), "image/jpeg");
        assert!(
            Cover { mime: "image/png".into(), data: None, width: 0, height: 0, depth: 0, picture_type: 3 }.fits_mp4()
        );
    }
}
