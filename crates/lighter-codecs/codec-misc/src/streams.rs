//! Compressed-stream wrappers used by the tar codec: detection, decoding (pure Rust for every
//! format, since the input is untrusted) and maximum-ratio encoding.

use std::io::{self, BufRead, Read, Write};

use lighter_plugin_sdk::CodecError;
use lighter_plugin_sdk::common::Intensity;
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use xz_native::{Check, DecoderOptions, EncoderOptions, PRESET_EXTREME, XzReader, XzWriter};
use zstd::zstd_safe::CParameter;

use crate::common::{GIB, MIB, corrupt, from_io, limit, to_io};

/// Largest zstd window accepted when decoding (zstd's own default limit is 128 MiB; `--long=28`
/// archives need 256 MiB).
const ZSTD_MAX_WINDOW: u64 = 256 * MIB;
/// Largest LZMA2 dictionary memory accepted when decoding xz (`xz -9` needs 65 MiB).
const XZ_MEMLIMIT: u64 = GIB;
/// Seekable-zstd footer magic (zstd `contrib/seekable_format`).
const ZSTD_SEEKABLE_FOOTER: u32 = 0x8F92_EAB1;

pub(crate) const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
pub(crate) const XZ_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0];

/// The outer format of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wrapper {
    Plain,
    Gzip,
    Xz,
    Zstd,
}

impl Wrapper {
    pub(crate) fn detect(header: &[u8]) -> Wrapper {
        if header.starts_with(&[0x1F, 0x8B, 0x08]) {
            Wrapper::Gzip
        } else if header.starts_with(&XZ_MAGIC) {
            Wrapper::Xz
        } else if header.starts_with(&ZSTD_MAGIC) || is_skippable(header) {
            Wrapper::Zstd
        } else {
            Wrapper::Plain
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Wrapper::Plain => "tar",
            Wrapper::Gzip => "gzip",
            Wrapper::Xz => "xz",
            Wrapper::Zstd => "zstd",
        }
    }
}

fn is_skippable(header: &[u8]) -> bool {
    header.len() >= 4 && u32::from_le_bytes([header[0], header[1], header[2], header[3]]) & 0xFFFF_FFF0 == 0x184D_2A50
}

/// True when the file ends with a seekable-zstd seek table, whose frame index a re-encode
/// would invalidate.
pub(crate) fn is_seekable_zstd(tail: &[u8]) -> bool {
    tail.len() >= 4
        && u32::from_le_bytes([tail[tail.len() - 4], tail[tail.len() - 3], tail[tail.len() - 2], tail[tail.len() - 1]])
            == ZSTD_SEEKABLE_FOOTER
}

/// Decoder memory allowed while sniffing: enough for `xz -9` and `zstd --ultra -22`, while a
/// hostile 4 KiB header cannot make every sniff allocate a gigabyte.
pub(crate) const SNIFF_MEMORY: u64 = 128 * MIB;

/// Best-effort decoded prefix of a compressed header block (sniffing and size hints only),
/// decoding with at most `memory` bytes of dictionary or window (capped at the decode limits).
pub(crate) fn decoded_prefix(wrapper: Wrapper, header: &[u8], want: usize, memory: u64) -> Vec<u8> {
    match wrapper {
        Wrapper::Plain => header[..want.min(header.len())].to_vec(),
        Wrapper::Gzip => crate::gzip::inflate_prefix(header, want),
        Wrapper::Xz => {
            let mut out = Vec::with_capacity(want);
            let options = DecoderOptions::new().memlimit(memory.min(XZ_MEMLIMIT));
            let mut reader = XzReader::with_options(header, options);
            let mut buf = vec![0u8; want];
            while out.len() < want {
                match reader.read(&mut buf[..want - out.len()]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                }
            }
            out
        }
        Wrapper::Zstd => {
            let mut decoder = FrameDecoder::new();
            decoder.set_max_window_size(memory.min(ZSTD_MAX_WINDOW));
            let mut source = header;
            if decoder.reset(&mut source).is_err() {
                return Vec::new();
            }
            let mut out = Vec::new();
            while out.len() < want {
                let before = source.len();
                let ok = decoder.decode_blocks(&mut source, BlockDecodingStrategy::UptoBlocks(1)).is_ok();
                out.extend(decoder.collect().unwrap_or_default());
                if !ok || source.len() == before || decoder.is_finished() {
                    break;
                }
            }
            out.extend(decoder.collect().unwrap_or_default());
            out.truncate(want);
            out
        }
    }
}

/// Uncompressed content size a zstd frame header declares, if any.
pub(crate) fn zstd_content_size(header: &[u8]) -> Option<u64> {
    let mut decoder = FrameDecoder::new();
    decoder.set_max_window_size(ZSTD_MAX_WINDOW);
    decoder.reset(header).ok()?;
    Some(decoder.content_size()).filter(|&n| n > 0)
}

/// The integrity check an xz stream header declares, kept when re-encoding.
pub(crate) fn xz_check(header: &[u8]) -> Check {
    match header.get(7).map(|b| b & 0x0F) {
        Some(0) => Check::None,
        Some(1) => Check::Crc32,
        Some(10) => Check::Sha256,
        _ => Check::Crc64,
    }
}

/// Maps a decoder error carried through `io::Error` to an actionable codec error.
pub(crate) fn decode_error(error: io::Error, wrapper: Wrapper) -> CodecError {
    if let Some(inner) = error.get_ref().and_then(|e| e.downcast_ref::<CodecError>()) {
        return inner.clone();
    }
    if let Some(xz) = error.get_ref().and_then(|e| e.downcast_ref::<xz_native::Error>()) {
        return match xz {
            xz_native::Error::MemLimit => limit(format!(
                "xz data needs more than {} of memory to decode",
                lighter_plugin_sdk::bytesize::format_si(XZ_MEMLIMIT)
            )),
            xz_native::Error::Options | xz_native::Error::UnsupportedCheck => {
                CodecError::Unsupported(format!("xz stream uses an unsupported filter or check: {xz}"))
            }
            other => corrupt(format!("xz data is damaged: {other}")),
        };
    }
    match error.kind() {
        io::ErrorKind::UnexpectedEof => corrupt(format!("{} data is truncated", wrapper.name())),
        io::ErrorKind::Other | io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
            corrupt(format!("{} data is damaged: {error}", wrapper.name()))
        }
        _ => from_io(error),
    }
}

/// Decodes every frame of a zstd stream (skippable frames are passed over), verifying each
/// frame's content checksum.
pub(crate) struct ZstdFrames<R> {
    source: R,
    decoder: FrameDecoder,
    active: bool,
    started: bool,
    pending: Vec<u8>,
    pos: usize,
    produced: u64,
    max: u64,
    pub(crate) skipped_frames: u32,
}

impl<R: BufRead> ZstdFrames<R> {
    pub(crate) fn new(source: R, max: u64) -> Self {
        let mut decoder = FrameDecoder::new();
        decoder.set_max_window_size(ZSTD_MAX_WINDOW);
        Self {
            source,
            decoder,
            active: false,
            started: false,
            pending: Vec::new(),
            pos: 0,
            produced: 0,
            max,
            skipped_frames: 0,
        }
    }

    fn frame_error(error: FrameDecoderError) -> CodecError {
        match error {
            FrameDecoderError::WindowSizeTooBig { requested, .. } => limit(format!(
                "zstd frame needs a {} window; Lighter decodes windows up to {}",
                lighter_plugin_sdk::bytesize::format_si(requested),
                lighter_plugin_sdk::bytesize::format_si(ZSTD_MAX_WINDOW)
            )),
            FrameDecoderError::DictNotProvided { dict_id } => {
                CodecError::Unsupported(format!("zstd frame needs external dictionary {dict_id}"))
            }
            other => corrupt(format!("zstd data is damaged: {other}")),
        }
    }

    /// Next decoded bytes into `pending`; false at the end of the stream.
    fn fill(&mut self) -> Result<bool, CodecError> {
        loop {
            if self.active {
                if !self.decoder.is_finished() {
                    self.decoder
                        .decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBytes(MIB as usize))
                        .map_err(Self::frame_error)?;
                }
                let finished = self.decoder.is_finished();
                let bytes = self.decoder.collect().unwrap_or_default();
                if finished {
                    self.active = false;
                    if let Some(expected) = self.decoder.get_checksum_from_data()
                        && self.decoder.get_calculated_checksum() != Some(expected)
                    {
                        return Err(corrupt("zstd checksum mismatch: the data is damaged"));
                    }
                }
                if !bytes.is_empty() {
                    self.produced += bytes.len() as u64;
                    if self.produced > self.max {
                        return Err(limit("decompression-bomb guard"));
                    }
                    self.pending = bytes;
                    self.pos = 0;
                    return Ok(true);
                }
                continue;
            }
            if self.source.fill_buf().map_err(from_io)?.is_empty() {
                if !self.started {
                    return Err(corrupt("zstd stream is empty"));
                }
                return Ok(false);
            }
            let mut magic = [0u8; 4];
            self.source.read_exact(&mut magic).map_err(|_| corrupt("zstd data is truncated"))?;
            self.started = true;
            if is_skippable(&magic) {
                let mut len = [0u8; 4];
                self.source.read_exact(&mut len).map_err(|_| corrupt("zstd data is truncated"))?;
                let len = u64::from(u32::from_le_bytes(len));
                let skipped = io::copy(&mut (&mut self.source).take(len), &mut io::sink()).map_err(from_io)?;
                if skipped != len {
                    return Err(corrupt("zstd skippable frame is truncated"));
                }
                self.skipped_frames += 1;
                continue;
            }
            match self.decoder.reset((&magic[..]).chain(&mut self.source)) {
                Ok(()) => self.active = true,
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::BadMagicNumber(_))) => {
                    return Err(corrupt("unexpected data after the last zstd frame"));
                }
                Err(e) => return Err(Self::frame_error(e)),
            }
        }
    }
}

impl<R: BufRead> Read for ZstdFrames<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.pending.len() && !self.fill().map_err(to_io)? {
            return Ok(0);
        }
        let n = buf.len().min(self.pending.len() - self.pos);
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// An xz reader for untrusted input (all concatenated streams, checks verified, memory capped).
pub(crate) fn xz_reader<R: BufRead>(source: R) -> XzReader<R> {
    XzReader::with_options(source, DecoderOptions::new().memlimit(XZ_MEMLIMIT))
}

/// Settings for the zstd encoder.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ZstdSettings {
    pub(crate) intensity: Intensity,
    /// Exact input size, written to the frame header.
    pub(crate) exact_size: Option<u64>,
    /// Estimated input size, used to size the match tables.
    pub(crate) size_hint: Option<u64>,
    /// The job's thread budget (`ResolvedConfig::thread_budget`).
    pub(crate) threads: usize,
}

impl ZstdSettings {
    fn level(self) -> i32 {
        if self.intensity == Intensity::Aggressive { 22 } else { 19 }
    }

    fn size(self) -> Option<u64> {
        self.exact_size.or(self.size_hint)
    }

    /// Long-distance matching needs a long window; inputs smaller than the window do not.
    fn window_log(self) -> u32 {
        let size = self.size().unwrap_or(u64::MAX).max(1);
        (64 - (size - 1).leading_zeros()).clamp(10, 27)
    }

    /// zstd's own worker threads: the job's thread budget, but only when the input spans more
    /// than one multithreading job (4 windows), and never more workers than memory allows (every
    /// level-22 worker holds over a gigabyte of match tables). 0 compresses on the calling thread.
    fn workers(self) -> u32 {
        let job = if self.intensity == Intensity::Aggressive { 4 << self.window_log() } else { 32 * MIB };
        if self.threads <= 1 || self.size().is_some_and(|size| size <= job) {
            return 0;
        }
        let memory_cap = if self.level() >= 22 { 2 } else { 8 };
        self.threads.min(memory_cap) as u32
    }
}

pub(crate) type ZstdEncoder<W> = zstd::stream::write::Encoder<'static, W>;

pub(crate) fn zstd_encoder<W: Write>(out: W, settings: ZstdSettings) -> Result<ZstdEncoder<W>, CodecError> {
    let config = |e: io::Error| CodecError::Other(format!("zstd encoder rejected its settings: {e}"));
    let mut encoder = zstd::stream::write::Encoder::new(out, settings.level()).map_err(config)?;
    encoder.include_checksum(true).map_err(config)?;
    match (settings.exact_size, settings.size_hint) {
        (Some(size), _) => {
            encoder.set_pledged_src_size(Some(size)).map_err(config)?;
            encoder.include_contentsize(true).map_err(config)?;
        }
        (None, Some(hint)) => {
            encoder.set_parameter(CParameter::SrcSizeHint(hint.min(i32::MAX as u64) as u32)).map_err(config)?;
        }
        (None, None) => {}
    }
    if settings.intensity == Intensity::Aggressive {
        encoder.long_distance_matching(true).map_err(config)?;
        encoder.window_log(settings.window_log()).map_err(config)?;
    }
    let workers = settings.workers();
    if workers > 0 {
        encoder.multithread(workers).map_err(config)?;
    }
    Ok(encoder)
}

/// xz at preset 9 (9e when Aggressive) with the dictionary trimmed to the data and the
/// original integrity check.
pub(crate) fn xz_writer<W: Write>(
    out: W,
    intensity: Intensity,
    check: Check,
    size_hint: Option<u64>,
) -> Result<XzWriter<W>, CodecError> {
    let preset = if intensity == Intensity::Aggressive { 9 | PRESET_EXTREME } else { 9 };
    let config = |e: xz_native::Error| CodecError::Other(format!("xz encoder rejected its settings: {e}"));
    let mut options = EncoderOptions::preset(preset).map_err(config)?.check(check);
    if let Some(size) = size_hint {
        // A dictionary larger than the data costs encoder and decoder memory and buys nothing.
        let fit = size.max(4096).next_power_of_two().min(u64::from(u32::MAX)) as u32;
        options.lzma.dict_size = options.lzma.dict_size.min(fit);
    }
    XzWriter::with_options(out, options).map_err(|e| from_io(e.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::digest_reader;

    #[test]
    fn zstd_multi_frame_with_skippable_frames() {
        let a = b"first frame ".repeat(1000);
        let b = b"second frame ".repeat(1000);
        let mut data = vec![0x50, 0x2A, 0x4D, 0x18, 3, 0, 0, 0, 1, 2, 3];
        data.extend(zstd::encode_all(&a[..], 3).unwrap());
        data.extend(zstd::encode_all(&b[..], 19).unwrap());
        let mut reader = ZstdFrames::new(&data[..], u64::MAX);
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, [a.clone(), b].concat());
        assert_eq!(reader.skipped_frames, 1);

        let mut checked = zstd::stream::Encoder::new(Vec::new(), 3).unwrap();
        checked.include_checksum(true).unwrap();
        checked.write_all(&b"checksummed frame with varied 0123456789 content ".repeat(200)).unwrap();
        let mut damaged = checked.finish().unwrap();
        let mid = damaged.len() / 2;
        damaged[mid] ^= 0x55;
        assert!(digest_reader(ZstdFrames::new(&damaged[..], u64::MAX)).is_err());

        let mut trailing = zstd::encode_all(&a[..], 3).unwrap();
        trailing.extend_from_slice(b"garbage!");
        assert!(digest_reader(ZstdFrames::new(&trailing[..], u64::MAX)).is_err());

        let bomb = zstd::encode_all(&vec![0u8; 4 * MIB as usize][..], 3).unwrap();
        let err = digest_reader(ZstdFrames::new(&bomb[..], MIB)).unwrap_err();
        assert!(matches!(err, CodecError::LimitExceeded(_)));
    }

    #[test]
    fn zstd_encoder_roundtrips_with_ruzstd() {
        let data = b"lighter tarball payload ".repeat(5000);
        for intensity in [Intensity::Balanced, Intensity::Aggressive] {
            let settings = ZstdSettings { intensity, exact_size: Some(data.len() as u64), size_hint: None, threads: 4 };
            let mut encoder = zstd_encoder(Vec::new(), settings).unwrap();
            encoder.write_all(&data).unwrap();
            let packed = encoder.finish().unwrap();
            assert_eq!(zstd_content_size(&packed), Some(data.len() as u64));
            let mut out = Vec::new();
            ZstdFrames::new(&packed[..], u64::MAX).read_to_end(&mut out).unwrap();
            assert_eq!(out, data);
        }
    }

    #[test]
    fn zstd_workers_stay_within_the_thread_budget() {
        let settings = |intensity, size: u64, threads| ZstdSettings {
            intensity,
            exact_size: Some(size),
            size_hint: None,
            threads,
        };
        assert_eq!(settings(Intensity::Balanced, 4 * GIB, 1).workers(), 0, "a budget of one stays on this thread");
        assert_eq!(settings(Intensity::Balanced, 4 * GIB, 3).workers(), 3);
        assert_eq!(settings(Intensity::Balanced, 4 * GIB, 64).workers(), 8, "memory caps level 19");
        assert_eq!(settings(Intensity::Aggressive, 4 * GIB, 64).workers(), 2, "memory caps level 22");
        assert_eq!(settings(Intensity::Balanced, 16 * MIB, 8).workers(), 0, "one job needs no workers");
        assert_eq!(settings(Intensity::Aggressive, 256 * MIB, 8).workers(), 0, "LDM jobs span four windows");
    }

    #[test]
    fn xz_roundtrip_keeps_check() {
        let data = b"xz payload with some repetition ".repeat(3000);
        let mut writer = xz_writer(Vec::new(), Intensity::Balanced, Check::Crc32, Some(data.len() as u64)).unwrap();
        writer.write_all(&data).unwrap();
        let packed = writer.finish().unwrap();
        assert_eq!(xz_check(&packed), Check::Crc32);
        let mut out = Vec::new();
        xz_reader(&packed[..]).read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
        assert_eq!(decoded_prefix(Wrapper::Xz, &packed, 16, SNIFF_MEMORY), &data[..16]);
        assert_eq!(decoded_prefix(Wrapper::Xz, &packed, 16, 4096), b"", "the dictionary needs more than 4 KiB");

        let mut damaged = packed.clone();
        let mid = damaged.len() / 2;
        damaged[mid] ^= 0x10;
        let err = xz_reader(&damaged[..]).read_to_end(&mut Vec::new()).unwrap_err();
        assert!(matches!(decode_error(err, Wrapper::Xz), CodecError::Corrupt(_)));
    }

    #[test]
    fn detection() {
        assert_eq!(Wrapper::detect(&[0x1F, 0x8B, 8, 0]), Wrapper::Gzip);
        assert_eq!(Wrapper::detect(&XZ_MAGIC), Wrapper::Xz);
        assert_eq!(Wrapper::detect(&ZSTD_MAGIC), Wrapper::Zstd);
        assert_eq!(Wrapper::detect(b"file.txt"), Wrapper::Plain);
        assert!(is_seekable_zstd(&[0, 0xB1, 0xEA, 0x92, 0x8F]));
    }
}
