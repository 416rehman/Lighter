//! Deflate engines: zenzop (Zopfli) to encode at maximum ratio, miniz_oxide (through flate2) to
//! decode with exact-size and expansion limits.

use std::io::{self, BufRead, Read, Write};
use std::num::NonZeroU64;

use flate2::{Decompress, FlushDecompress, Status};
use lighter_plugin_sdk::common::Intensity;
use lighter_plugin_sdk::{CodecError, ProgressSink};
use zenzop::{Stop, StopReason};

use crate::common::{MIB, corrupt, from_io, limit, to_io};

/// Zopfli processes input in master blocks of this size (its own internal unit); feeding the
/// encoder in these chunks keeps memory bounded and the 32 KiB window intact across chunks.
const MASTER_BLOCK: usize = 1_000_000;

/// How hard Zopfli works on one stream.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Effort {
    iterations: u64,
}

impl Effort {
    /// Iterations by intensity, scaled down for large streams so throughput stays within a
    /// fixed time budget per megabyte. (zenzop's deadline mode would fall back to literal-only
    /// blocks, which is worse than fewer iterations everywhere.)
    pub(crate) fn new(intensity: Intensity, len: u64) -> Self {
        let base: u64 = match intensity {
            Intensity::Lossless => 10,
            Intensity::Balanced => 15,
            Intensity::Aggressive => 40,
        };
        let iterations = match len {
            0..=0x40_0000 => base,
            0x40_0001..=0x200_0000 => (base / 3).max(3),
            _ => (base / 8).max(1),
        };
        Self { iterations }
    }

    fn options(self) -> zenzop::Options {
        let mut options = zenzop::Options::default();
        options.iteration_count = NonZeroU64::new(self.iterations).unwrap_or(NonZeroU64::MIN);
        options.iterations_without_improvement = NonZeroU64::new(8).unwrap_or(NonZeroU64::MIN);
        options.enhanced = true;
        options
    }
}

/// Lets a cancelled job abort Zopfli between blocks and iterations.
struct JobStop<'a>(&'a dyn ProgressSink);

impl Stop for JobStop<'_> {
    fn check(&self) -> Result<(), StopReason> {
        if self.0.is_cancelled() { Err(StopReason::Cancelled) } else { Ok(()) }
    }
}

fn encoder_error(error: io::Error, sink: &dyn ProgressSink) -> CodecError {
    if sink.is_cancelled() { CodecError::Cancelled } else { from_io(error) }
}

/// Raw Deflate (RFC 1951) of `data` at maximum ratio.
pub(crate) fn deflate(data: &[u8], effort: Effort, sink: &dyn ProgressSink) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    deflate_to(data, effort, sink, &mut out)?;
    Ok(out)
}

/// Raw Deflate of `data` appended to `out`.
pub(crate) fn deflate_to<W: Write>(
    data: &[u8],
    effort: Effort,
    sink: &dyn ProgressSink,
    out: W,
) -> Result<W, CodecError> {
    let stop = JobStop(sink);
    let mut encoder = zenzop::DeflateEncoder::with_stop(effort.options(), out, stop);
    for chunk in data.chunks(MASTER_BLOCK) {
        encoder.write_all(chunk).map_err(|e| encoder_error(e, sink))?;
    }
    let result = encoder.finish().map_err(|e| encoder_error(e, sink))?;
    Ok(result.into_inner())
}

/// Raw Deflate of everything `reader` yields, written to `out`. Returns the writer.
pub(crate) fn deflate_stream<R: Read, W: Write>(
    mut reader: R,
    effort: Effort,
    sink: &dyn ProgressSink,
    out: W,
) -> Result<W, CodecError> {
    let stop = JobStop(sink);
    let mut encoder = zenzop::DeflateEncoder::with_stop(effort.options(), out, stop);
    let mut buf = vec![0u8; MASTER_BLOCK];
    loop {
        let filled = read_full(&mut reader, &mut buf)?;
        if filled == 0 {
            break;
        }
        encoder.write_all(&buf[..filled]).map_err(|e| encoder_error(e, sink))?;
        if filled < buf.len() {
            break;
        }
    }
    let result = encoder.finish().map_err(|e| encoder_error(e, sink))?;
    Ok(result.into_inner())
}

/// Fills `buf` unless the reader ends first; returns the number of bytes read.
pub(crate) fn read_full(reader: &mut impl Read, buf: &mut [u8]) -> Result<usize, CodecError> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(from_io(e)),
        }
    }
    Ok(filled)
}

/// zlib (RFC 1950) at maximum ratio: header `78 DA`, raw deflate, Adler-32.
pub(crate) fn zlib(data: &[u8], effort: Effort, sink: &dyn ProgressSink) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    out.extend_from_slice(&[0x78, 0xDA]);
    let mut out = deflate_to(data, effort, sink, out)?;
    out.extend_from_slice(&adler32(data).to_be_bytes());
    Ok(out)
}

pub(crate) fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let (mut a, mut b) = (1u32, 0u32);
    // 5552 is the largest n with 255n(n+1)/2 + (n+1)(MOD-1) < 2^32, so sums cannot overflow.
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

/// Inflates a complete raw Deflate stream that must expand to exactly `expected` bytes.
pub(crate) fn inflate_exact(data: &[u8], expected: usize) -> Result<Vec<u8>, CodecError> {
    let (out, consumed) = inflate_raw(data, expected)?;
    if out.len() != expected {
        return Err(corrupt(format!("deflate stream expands to {} bytes, expected {expected}", out.len())));
    }
    if consumed != data.len() {
        return Err(corrupt("data follows the end of the deflate stream"));
    }
    Ok(out)
}

/// Inflates a zlib stream that must expand to exactly `expected` bytes and checks its Adler-32.
pub(crate) fn inflate_zlib_exact(data: &[u8], expected: usize) -> Result<Vec<u8>, CodecError> {
    let [cmf, flg, ..] = data else { return Err(corrupt("zlib stream is truncated")) };
    if cmf & 0x0F != 8 || (u16::from(*cmf) << 8 | u16::from(*flg)) % 31 != 0 {
        return Err(corrupt("invalid zlib header"));
    }
    if flg & 0x20 != 0 {
        return Err(CodecError::Unsupported("zlib stream needs a preset dictionary".into()));
    }
    let body = &data[2..];
    let (out, consumed) = inflate_raw(body, expected)?;
    if out.len() != expected {
        return Err(corrupt(format!("zlib stream expands to {} bytes, expected {expected}", out.len())));
    }
    let trailer = body.get(consumed..consumed + 4).ok_or_else(|| corrupt("zlib stream is missing its checksum"))?;
    if u32::from_be_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]) != adler32(&out) {
        return Err(corrupt("zlib checksum mismatch"));
    }
    Ok(out)
}

/// Inflates until the end of the stream or until `max` output bytes (more is an error).
/// Returns the output and the number of input bytes consumed.
fn inflate_raw(data: &[u8], max: usize) -> Result<(Vec<u8>, usize), CodecError> {
    let mut state = Decompress::new(false);
    // One spare byte so a stream longer than `max` is detected instead of stalling at capacity.
    let mut out = Vec::with_capacity(max.saturating_add(1).min(64 * MIB as usize));
    loop {
        if out.len() == out.capacity() {
            out.reserve((out.len() / 2).clamp(64 * 1024, 64 * MIB as usize));
        }
        let (in_before, out_before) = (state.total_in(), out.len());
        let status = state
            .decompress_vec(&data[in_before as usize..], &mut out, FlushDecompress::Finish)
            .map_err(|e| corrupt(format!("invalid deflate data: {e}")))?;
        if out.len() > max {
            return Err(corrupt(format!("deflate stream expands beyond the declared {max} bytes")));
        }
        if status == Status::StreamEnd {
            return Ok((out, state.total_in() as usize));
        }
        let progressed = state.total_in() != in_before || out.len() != out_before;
        if !progressed && out.len() < out.capacity() {
            return Err(corrupt("deflate stream is truncated"));
        }
    }
}

/// Streams the output of a raw Deflate stream read from a `BufRead`, leaving the reader
/// positioned right after the stream's last byte (gzip trailers and following members).
pub(crate) struct Inflater<R> {
    inner: R,
    state: Decompress,
    done: bool,
    produced: u64,
    max: u64,
}

impl<R: BufRead> Inflater<R> {
    /// `max` caps the decompressed size (zip-bomb check); exceeding it is `LimitExceeded`.
    pub(crate) fn new(inner: R, max: u64) -> Self {
        Self { inner, state: Decompress::new(false), done: false, produced: 0, max }
    }

    /// Prepares for the next stream (the next gzip member) with a new expansion allowance.
    pub(crate) fn restart(&mut self, max: u64) {
        self.state.reset(false);
        self.done = false;
        self.produced = 0;
        self.max = max;
    }

    pub(crate) fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }
}

impl<R: BufRead> Read for Inflater<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        loop {
            let input = self.inner.fill_buf()?;
            let eof = input.is_empty();
            let before_in = self.state.total_in();
            let before_out = self.state.total_out();
            let status = self
                .state
                .decompress(input, buf, if eof { FlushDecompress::Finish } else { FlushDecompress::None })
                .map_err(|e| to_io(corrupt(format!("invalid deflate data: {e}"))))?;
            let consumed = (self.state.total_in() - before_in) as usize;
            let written = (self.state.total_out() - before_out) as usize;
            self.inner.consume(consumed);
            self.produced += written as u64;
            if self.produced > self.max {
                return Err(to_io(limit(format!(
                    "compressed data expands beyond {} bytes (decompression-bomb guard)",
                    self.max
                ))));
            }
            if status == Status::StreamEnd {
                self.done = true;
                return Ok(written);
            }
            if written > 0 {
                return Ok(written);
            }
            if eof {
                return Err(to_io(corrupt("deflate stream is truncated")));
            }
            if consumed == 0 && status == Status::BufError {
                return Err(to_io(corrupt("deflate stream stalled")));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::NullSink;

    fn sample(len: usize) -> Vec<u8> {
        let words = ["lighter ", "deflate ", "zopfli ", "archive ", "graphite "];
        let mut out = Vec::with_capacity(len);
        let mut state = 0x1234_5678u32;
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            out.extend_from_slice(words[(state % 5) as usize].as_bytes());
        }
        out.truncate(len);
        out
    }

    #[test]
    fn deflate_roundtrips_and_beats_default_zlib() {
        let data = sample(200_000);
        let packed = deflate(&data, Effort::new(Intensity::Balanced, data.len() as u64), &NullSink).unwrap();
        assert_eq!(inflate_exact(&packed, data.len()).unwrap(), data);
        let mut reference = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        reference.write_all(&data).unwrap();
        assert!(packed.len() < reference.finish().unwrap().len());
    }

    #[test]
    fn zlib_roundtrip_checks_adler() {
        let data = sample(10_000);
        let packed = zlib(&data, Effort::new(Intensity::Lossless, 10_000), &NullSink).unwrap();
        assert_eq!(inflate_zlib_exact(&packed, data.len()).unwrap(), data);
        let mut broken = packed.clone();
        let last = broken.len() - 1;
        broken[last] ^= 1;
        assert!(matches!(inflate_zlib_exact(&broken, data.len()), Err(CodecError::Corrupt(_))));
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn inflate_rejects_size_mismatch_and_garbage() {
        let data = sample(5000);
        let packed = deflate(&data, Effort::new(Intensity::Lossless, 5000), &NullSink).unwrap();
        assert!(inflate_exact(&packed, 4999).is_err());
        assert!(inflate_exact(&packed, 5001).is_err());
        assert!(inflate_exact(&packed[..packed.len() / 2], 5000).is_err());
        assert!(inflate_exact(&[0xFF, 0xFF, 0xFF, 0xFF], 10).is_err());
    }

    #[test]
    fn streaming_inflater_stops_at_stream_end_and_guards_expansion() {
        let data = vec![0u8; 3 * MIB as usize];
        let mut packed = deflate(&data, Effort::new(Intensity::Lossless, data.len() as u64), &NullSink).unwrap();
        packed.extend_from_slice(b"TRAILER");
        let mut inflater = Inflater::new(&packed[..], u64::MAX);
        let mut out = Vec::new();
        inflater.read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
        assert_eq!(*inflater.get_mut(), &b"TRAILER"[..]);

        let mut bomb = Inflater::new(&packed[..], MIB);
        let err = from_io(bomb.read_to_end(&mut Vec::new()).unwrap_err());
        assert!(matches!(err, CodecError::LimitExceeded(_)), "{err:?}");
    }

    #[test]
    fn cancellation_stops_zopfli() {
        let data = sample(2 * MIB as usize);
        let sink = crate::common::testing::cancelled_sink();
        let err = deflate(&data, Effort::new(Intensity::Aggressive, data.len() as u64), &sink).unwrap_err();
        assert_eq!(err, CodecError::Cancelled);
    }
}
