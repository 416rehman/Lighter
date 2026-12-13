//! GZip (RFC 1952): every member's Deflate stream is re-encoded with Zopfli; the `.gz` stays a
//! `.gz`. Headers keep FNAME/MTIME under Metadata=Keep and become `gzip -n` headers under Strip.

use std::io::{self, BufRead, BufReader, Read, Write};

use lighter_plugin_sdk::common::MetadataMode;
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig, groups,
};

use crate::common::{
    Digest, GIB, MIB, Output, Tracked, already_optimal, check_cancelled, corrupt, digest_reader, from_io, limit,
    note_target, open_input, to_io,
};
use crate::deflate::{Effort, Inflater, deflate_stream};
use crate::tar::TarValidator;

/// Decompressed bytes allowed per compressed byte before the input is treated as a bomb. Real
/// text and tarballs stay far below 200:1; Deflate itself tops out near 1032:1.
pub(crate) const MAX_RATIO: u64 = 200;
/// Floor of the expansion allowance, so small files of zeros still pass.
pub(crate) const RATIO_FLOOR: u64 = 64 * MIB;
/// Absolute cap on decompressed bytes per input.
pub(crate) const MAX_EXPANDED: u64 = 64 * GIB;
/// FNAME/FCOMMENT longer than this are treated as corrupt (gzip writes file names).
const MAX_HEADER_STRING: usize = 64 * 1024;

const FHCRC: u8 = 2;
const FEXTRA: u8 = 4;
const FNAME: u8 = 8;
const FCOMMENT: u8 = 16;

/// GZip members.
#[derive(Debug, Default)]
pub struct GzipCodec;

impl CodecPlugin for GzipCodec {
    fn id(&self) -> &'static str {
        "gz"
    }

    fn group_id(&self) -> &'static str {
        groups::MISC
    }

    fn display_name(&self) -> &'static str {
        "GZIP"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["gz", "gzip"]
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        sniff(header)
    }

    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }

    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        crate::common::within_thread_budget(config, || recompress(input, config, sink, None))
    }
}

/// 200 for a gzip member; 100 when the payload is a tarball or SVG so the tar codec and the
/// image group's SVGZ handling win.
fn sniff(header: &[u8]) -> u8 {
    if !header.starts_with(&[0x1F, 0x8B, 0x08]) || header.get(3).is_some_and(|f| f & 0xE0 != 0) {
        return 0;
    }
    let prefix = inflate_prefix(header, 512);
    if looks_like_tar(&prefix) || looks_like_svg(&prefix) { 100 } else { 200 }
}

/// Best-effort decompressed prefix of a gzip header block (for sniffing only).
pub(crate) fn inflate_prefix(data: &[u8], want: usize) -> Vec<u8> {
    let mut reader = data;
    let Ok(Some(_)) = read_header(&mut reader, true) else { return Vec::new() };
    let mut state = flate2::Decompress::new(false);
    let mut out = Vec::with_capacity(want);
    let _ = state.decompress_vec(reader, &mut out, flate2::FlushDecompress::None);
    out
}

pub(crate) fn looks_like_tar(block: &[u8]) -> bool {
    block.len() >= 263 && (&block[257..262] == b"ustar" || crate::tar::header_checksum_ok(block))
}

fn looks_like_svg(prefix: &[u8]) -> bool {
    let text = String::from_utf8_lossy(prefix);
    text.contains("<svg") && !text.contains("<html")
}

/// One member header, kept byte for byte.
#[derive(Debug, Clone)]
pub(crate) struct Header {
    pub(crate) raw: Vec<u8>,
    pub(crate) os: u8,
    /// Why this member's block structure must not change (dictzip, BGZF).
    pub(crate) indexed: Option<&'static str>,
}

impl Header {
    /// The `gzip -n` equivalent: no name, comment, extra field or header CRC, MTIME 0.
    pub(crate) fn stripped(&self) -> Vec<u8> {
        vec![0x1F, 0x8B, 0x08, 0, 0, 0, 0, 0, 2, self.os]
    }
}

fn read_byte<R: BufRead>(reader: &mut R, raw: &mut Vec<u8>) -> Result<u8, CodecError> {
    let mut b = [0u8; 1];
    read_exact(reader, &mut b)?;
    raw.push(b[0]);
    Ok(b[0])
}

fn read_exact<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<(), CodecError> {
    reader.read_exact(buf).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => corrupt("gzip data is truncated"),
        _ => from_io(e),
    })
}

/// Reads the next member header. `None` at the end of the input, including the zero padding
/// some tape and block-device tools append after the last member.
pub(crate) fn read_header<R: BufRead>(reader: &mut R, first: bool) -> Result<Option<Header>, CodecError> {
    let peek = reader.fill_buf().map_err(from_io)?;
    if peek.is_empty() {
        return if first { Err(corrupt("file is empty")) } else { Ok(None) };
    }
    if !first && peek[0] == 0 {
        skip_zero_padding(reader)?;
        return Ok(None);
    }
    let mut fixed = [0u8; 10];
    read_exact(reader, &mut fixed)?;
    if fixed[..2] != [0x1F, 0x8B] {
        return Err(corrupt(if first { "not a gzip file" } else { "unexpected data after the last gzip member" }));
    }
    if fixed[2] != 8 {
        return Err(CodecError::Unsupported(format!("gzip compression method {} is not Deflate", fixed[2])));
    }
    let flags = fixed[3];
    if flags & 0xE0 != 0 {
        return Err(corrupt("gzip header has reserved flag bits set"));
    }
    let mut raw = fixed.to_vec();
    let mut indexed = None;
    if flags & FEXTRA != 0 {
        let mut len = [0u8; 2];
        read_exact(reader, &mut len)?;
        raw.extend_from_slice(&len);
        let mut extra = vec![0u8; usize::from(u16::from_le_bytes(len))];
        read_exact(reader, &mut extra)?;
        indexed = indexed_format(&extra);
        raw.extend_from_slice(&extra);
    }
    for flag in [FNAME, FCOMMENT] {
        if flags & flag != 0 {
            let start = raw.len();
            while read_byte(reader, &mut raw)? != 0 {
                if raw.len() - start > MAX_HEADER_STRING {
                    return Err(corrupt("gzip header string is not terminated"));
                }
            }
        }
    }
    if flags & FHCRC != 0 {
        let mut crc = [0u8; 2];
        read_exact(reader, &mut crc)?;
        if u16::from_le_bytes(crc) != crc32fast::hash(&raw) as u16 {
            return Err(corrupt("gzip header checksum mismatch"));
        }
        raw.extend_from_slice(&crc);
    }
    Ok(Some(Header { os: fixed[9], raw, indexed }))
}

/// dictzip (`RA`) and BGZF (`BC`) index their member or chunk layout; recompressing would break
/// random access, so such files are left alone.
fn indexed_format(mut extra: &[u8]) -> Option<&'static str> {
    while extra.len() >= 4 {
        let id = [extra[0], extra[1]];
        let len = usize::from(u16::from_le_bytes([extra[2], extra[3]]));
        match &id {
            b"RA" => return Some("dictzip (random-access) gzip is left unchanged to keep its chunk index valid"),
            b"BC" => return Some("BGZF (bioinformatics) gzip is left unchanged to keep its block index valid"),
            _ => {}
        }
        extra = extra.get(4 + len..)?;
    }
    None
}

fn skip_zero_padding<R: BufRead>(reader: &mut R) -> Result<(), CodecError> {
    loop {
        let buf = reader.fill_buf().map_err(from_io)?;
        if buf.is_empty() {
            return Ok(());
        }
        if buf.iter().any(|&b| b != 0) {
            return Err(corrupt("unexpected data after the last gzip member"));
        }
        let n = buf.len();
        reader.consume(n);
    }
}

/// Reads the member trailer and checks it against what the payload hashed to.
pub(crate) fn check_trailer<R: Read>(reader: &mut R, crc: u32, size: u64) -> Result<(), CodecError> {
    let mut trailer = [0u8; 8];
    read_exact(reader, &mut trailer)?;
    if u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]) != crc {
        return Err(corrupt("gzip CRC-32 mismatch: the data is damaged"));
    }
    if u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]) != size as u32 {
        return Err(corrupt("gzip size field does not match the data"));
    }
    Ok(())
}

/// Hashes a member's decompressed bytes on their way to the encoder and lets the tar codec
/// validate them.
struct Payload<'d, R> {
    inner: R,
    crc: crc32fast::Hasher,
    digest: &'d mut Digest,
    size: u64,
    tar: Option<&'d mut TarValidator>,
}

impl<R: Read> Read for Payload<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.crc.update(&buf[..n]);
        self.digest.update(&buf[..n]);
        if let Some(tar) = self.tar.as_deref_mut() {
            tar.feed(&buf[..n]).map_err(to_io)?;
        }
        self.size += n as u64;
        Ok(n)
    }
}

/// Decompressed-size cap for a compressed stream of `compressed` bytes.
pub(crate) fn expansion_cap(compressed: u64) -> u64 {
    compressed.saturating_mul(MAX_RATIO).clamp(RATIO_FLOOR, MAX_EXPANDED)
}

/// Reads the concatenated payload of every member, verifying each member's CRC and size.
pub(crate) struct GzipReader<R> {
    inflater: Inflater<R>,
    first: bool,
    in_member: bool,
    done: bool,
    crc: crc32fast::Hasher,
    member_size: u64,
    total: u64,
    cap: u64,
}

impl<R: BufRead> GzipReader<R> {
    /// `cap` bounds the total decompressed size (`LimitExceeded` beyond it).
    pub(crate) fn new(inner: R, cap: u64) -> Self {
        Self {
            inflater: Inflater::new(inner, cap),
            first: true,
            in_member: false,
            done: false,
            crc: crc32fast::Hasher::new(),
            member_size: 0,
            total: 0,
            cap,
        }
    }

    fn next_member(&mut self) -> Result<bool, CodecError> {
        if read_header(self.inflater.get_mut(), self.first)?.is_none() {
            return Ok(false);
        }
        self.first = false;
        self.in_member = true;
        self.crc = crc32fast::Hasher::new();
        self.member_size = 0;
        self.inflater.restart(self.cap - self.total);
        Ok(true)
    }
}

impl<R: BufRead> Read for GzipReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.done || buf.is_empty() {
                return Ok(0);
            }
            if !self.in_member && !self.next_member().map_err(to_io)? {
                self.done = true;
                return Ok(0);
            }
            let n = self.inflater.read(buf)?;
            if n > 0 {
                self.crc.update(&buf[..n]);
                self.member_size += n as u64;
                self.total += n as u64;
                return Ok(n);
            }
            let crc = std::mem::replace(&mut self.crc, crc32fast::Hasher::new()).finalize();
            check_trailer(self.inflater.get_mut(), crc, self.member_size).map_err(to_io)?;
            self.in_member = false;
        }
    }
}

/// Re-encodes every member with Zopfli. `tar` validates the payload when it is a tarball.
pub(crate) fn recompress(
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
    mut tar: Option<&mut TarValidator>,
) -> Result<OutputMeta, CodecError> {
    let strip = config.metadata() == MetadataMode::Strip;
    let effort = Effort::new(config.intensity(), input.len().saturating_mul(4));
    let cap = expansion_cap(input.len());
    let mut reader = BufReader::with_capacity(MIB as usize, Tracked::new(open_input(input)?, sink, input.len(), 0, 88));
    let mut output = Output::new(input.scratch(), input.len())?;
    let mut digest = Digest::default();
    let mut first = true;
    while let Some(header) = read_header(&mut reader, first)? {
        first = false;
        if let Some(reason) = header.indexed {
            return Err(already_optimal(reason));
        }
        let raw = if strip { header.stripped() } else { header.raw };
        output.write_all(&raw)?;
        let budget = cap.saturating_sub(digest.finish().1);
        let mut payload = Payload {
            inner: Inflater::new(&mut reader, budget),
            crc: crc32fast::Hasher::new(),
            digest: &mut digest,
            size: 0,
            tar: tar.as_deref_mut(),
        };
        deflate_stream(&mut payload, effort, sink, &mut output).map_err(|e| bomb_message(e, input.len()))?;
        let (crc, size) = (payload.crc.clone().finalize(), payload.size);
        drop(payload);
        check_trailer(&mut reader, crc, size)?;
        output.write_all(&crc.to_le_bytes())?;
        output.write_all(&(size as u32).to_le_bytes())?;
    }
    if let Some(tar) = tar {
        tar.finish()?;
    }
    let expected = digest.finish();
    if output.len() >= input.len() {
        return Err(already_optimal("GZip stream is already optimally compressed"));
    }
    let finished = output.finish()?;

    check_cancelled(sink)?;
    sink.progress(90);
    let decoded = digest_reader(GzipReader::new(BufReader::with_capacity(MIB as usize, finished.reader()?), u64::MAX))
        .map_err(|e| CodecError::Other(format!("recompressed gzip failed verification: {e}")))?;
    if decoded != expected {
        return Err(CodecError::Other("recompressed gzip failed verification: payload differs".into()));
    }
    sink.progress(100);
    let len = finished.len();
    Ok(note_target(finished.into_meta(input.extension())?, config, len))
}

pub(crate) fn bomb_message(error: CodecError, compressed: u64) -> CodecError {
    match error {
        CodecError::LimitExceeded(_) => limit(format!(
            "the data expands to more than {} (over {MAX_RATIO}:1 or above the absolute cap); refusing it as a likely decompression bomb",
            lighter_plugin_sdk::bytesize::format_si(expansion_cap(compressed))
        )),
        other => other,
    }
}

/// Wraps a writer in a gzip member with an already computed header.
#[cfg(test)]
pub(crate) fn gzip_bytes(data: &[u8], header: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::DeflateEncoder::new(header.to_vec(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    let mut out = encoder.finish().unwrap();
    out.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{ThreadSink, cancelled_sink};
    use lighter_plugin_sdk::{NullSink, OutputData, ParamValue};

    const PLAIN: [u8; 10] = [0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 3];

    fn text(len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0u32;
        while out.len() < len {
            out.extend_from_slice(format!("line {i}: the quick brown fox jumps over the lazy dog\n").as_bytes());
            i = i.wrapping_mul(1_103_515_245).wrapping_add(12_345) % 1000;
        }
        out.truncate(len);
        out
    }

    fn named_header(name: &str, mtime: u32) -> Vec<u8> {
        let mut h = vec![0x1F, 0x8B, 8, FNAME];
        h.extend_from_slice(&mtime.to_le_bytes());
        h.extend_from_slice(&[0, 3]);
        h.extend_from_slice(name.as_bytes());
        h.push(0);
        h
    }

    fn decode_all(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::MultiGzDecoder::new(data).read_to_end(&mut out).unwrap();
        out
    }

    fn run(data: Vec<u8>, config: &ResolvedConfig) -> Result<Vec<u8>, CodecError> {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("a.txt.gz", data, dir.path());
        let out = GzipCodec.compress(&input, config, &NullSink)?;
        assert_eq!(out.extension, "gz");
        Ok(match out.data {
            OutputData::Bytes(b) => b,
            OutputData::File(p) => std::fs::read(p).unwrap(),
        })
    }

    #[test]
    fn recompresses_and_keeps_header() {
        let payload = text(100_000);
        let original = gzip_bytes(&payload, &named_header("notes.txt", 1_700_000_000));
        let keep = ResolvedConfig::new().with("metadata", ParamValue::Enum(1));
        let out = run(original.clone(), &keep).unwrap();
        assert!(out.len() < original.len());
        assert_eq!(decode_all(&out), payload);
        assert_eq!(&out[..20], &original[..20], "FNAME and MTIME kept");

        let stripped = run(original, &ResolvedConfig::new()).unwrap();
        assert_eq!(&stripped[..10], &[0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 2, 3]);
        assert_eq!(decode_all(&stripped), payload);
    }

    #[test]
    fn multi_member_and_zero_padding() {
        let a = text(50_000);
        let b = text(70_000);
        let mut original = gzip_bytes(&a, &PLAIN);
        original.extend(gzip_bytes(&b, &PLAIN));
        original.extend([0u8; 512]);
        let out = run(original, &ResolvedConfig::new()).unwrap();
        assert_eq!(decode_all(&out), [a, b].concat());
    }

    #[test]
    fn corrupt_inputs() {
        let payload = text(10_000);
        let good = gzip_bytes(&payload, &PLAIN);
        let mut bad_crc = good.clone();
        let n = bad_crc.len();
        bad_crc[n - 6] ^= 0xFF;
        assert!(matches!(run(bad_crc, &ResolvedConfig::new()), Err(CodecError::Corrupt(m)) if m.contains("CRC")));
        assert!(matches!(run(good[..good.len() / 2].to_vec(), &ResolvedConfig::new()), Err(CodecError::Corrupt(_))));
        let mut garbage = good.clone();
        garbage.extend_from_slice(b"junk");
        assert!(matches!(run(garbage, &ResolvedConfig::new()), Err(CodecError::Corrupt(_))));
        let mut reserved = good;
        reserved[3] = 0x80;
        assert!(matches!(run(reserved, &ResolvedConfig::new()), Err(CodecError::Corrupt(_))));
        assert!(run(vec![0x1F, 0x8B, 8], &ResolvedConfig::new()).is_err());
    }

    #[test]
    fn bgzf_is_left_alone() {
        let mut header = vec![0x1F, 0x8B, 8, FEXTRA, 0, 0, 0, 0, 0, 0xFF, 6, 0, b'B', b'C', 2, 0, 0, 0];
        header[16] = 0x1B;
        let original = gzip_bytes(&text(40_000), &header);
        let err = run(original, &ResolvedConfig::new()).unwrap_err();
        assert!(matches!(err, CodecError::AlreadyOptimal(ref m) if m.contains("BGZF")), "{err:?}");
    }

    #[test]
    fn already_optimal_is_reported() {
        let payload = text(20_000);
        let first = run(gzip_bytes(&payload, &PLAIN), &ResolvedConfig::new()).unwrap();
        let err = run(first, &ResolvedConfig::new()).unwrap_err();
        assert!(matches!(err, CodecError::AlreadyOptimal(ref m) if m.contains("already")), "{err:?}");
    }

    #[test]
    fn zopfli_stays_within_the_thread_budget() {
        // Two Zopfli master blocks, each parsed in parallel ranges.
        let original = gzip_bytes(&text(1_200_000), &PLAIN);
        for threads in [1usize, 2] {
            let sink = ThreadSink::default();
            let config = ResolvedConfig::new()
                .with("intensity", ParamValue::Enum(0))
                .with(lighter_plugin_sdk::common::reserved::THREADS, ParamValue::Number(threads as f64));
            let dir = tempfile::tempdir().unwrap();
            let input = InputSource::from_bytes("big.log.gz", original.clone(), dir.path());
            GzipCodec.compress(&input, &config, &sink).unwrap();
            sink.assert_within(threads);
        }
    }

    #[test]
    fn bomb_guard() {
        let zeros = vec![0u8; 80 * MIB as usize];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&zeros).unwrap();
        let bomb = encoder.finish().unwrap();
        assert!(matches!(run(bomb, &ResolvedConfig::new()), Err(CodecError::LimitExceeded(_))));
    }

    #[test]
    fn sniffing() {
        let plain = gzip_bytes(&text(1000), &PLAIN);
        assert_eq!(sniff(&plain), 200);
        let svg = gzip_bytes(b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>", &PLAIN);
        assert_eq!(sniff(&svg), 100);
        let mut block = vec![0u8; 1024];
        block[..5].copy_from_slice(b"a.txt");
        block[257..263].copy_from_slice(b"ustar\0");
        assert_eq!(sniff(&gzip_bytes(&block, &PLAIN)), 100);
        assert_eq!(sniff(b"PK\x03\x04"), 0);
    }

    #[test]
    fn cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("a.gz", gzip_bytes(&text(2_000_000), &PLAIN), dir.path());
        let err = GzipCodec.compress(&input, &ResolvedConfig::new(), &cancelled_sink()).unwrap_err();
        assert_eq!(err, CodecError::Cancelled);
    }

    #[test]
    fn to_io_roundtrip_keeps_variant() {
        assert_eq!(from_io(to_io(CodecError::Cancelled)), CodecError::Cancelled);
    }
}
