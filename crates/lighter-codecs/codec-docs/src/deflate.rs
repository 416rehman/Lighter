//! Deflate encoders (Zopfli within a per-document budget, zlib-rs level 9 otherwise) and bounded
//! inflaters for untrusted input.

use std::num::NonZeroU64;

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::limits::{ZOPFLI_BUDGET_MS, ZOPFLI_MIN_INPUT};

/// Output framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Framing {
    /// RFC 1950, as PDF `FlateDecode` expects.
    Zlib,
    /// RFC 1951, as ZIP method 8 stores.
    Raw,
}

/// How much Zopfli work one document may still spend. Zopfli is 3-14% smaller than zlib -9 on
/// document data but 100-1000x slower, with a fixed cost of about 25 ms per call, so its time
/// is modelled and capped per document; everything else uses zlib-rs at level 9.
#[derive(Debug)]
pub(crate) struct Budget {
    zopfli_ms_left: u64,
}

impl Budget {
    pub(crate) fn new() -> Self {
        Self { zopfli_ms_left: ZOPFLI_BUDGET_MS }
    }

    /// zlib-rs only, for work that is repeated (target-size retries).
    pub(crate) fn none() -> Self {
        Self { zopfli_ms_left: 0 }
    }

    /// Modelled Zopfli time on this machine class: ~25 ms per call plus ~100 KB/s.
    fn cost_ms(len: usize) -> u64 {
        25 + len as u64 / 100
    }

    fn take_zopfli(&mut self, len: usize) -> bool {
        let cost = Self::cost_ms(len);
        if len >= ZOPFLI_MIN_INPUT && cost <= self.zopfli_ms_left {
            self.zopfli_ms_left -= cost;
            true
        } else {
            false
        }
    }
}

/// The smallest deflate encoding this budget allows.
pub(crate) fn compress(data: &[u8], framing: Framing, budget: &mut Budget) -> Vec<u8> {
    refine(data, framing, zlib_rs(data, framing, 9), budget)
}

/// `level9` (zlib-rs level 9 of `data`), or Zopfli's encoding when the budget allows it and it
/// is smaller.
pub(crate) fn refine(data: &[u8], framing: Framing, level9: Vec<u8>, budget: &mut Budget) -> Vec<u8> {
    if budget.take_zopfli(data.len())
        && let Some(out) = zopfli(data, framing)
        && out.len() < level9.len()
    {
        return out;
    }
    level9
}

/// zlib-rs at the given level (used for intermediates and as the Zopfli fallback).
pub(crate) fn zlib_rs(data: &[u8], framing: Framing, level: u32) -> Vec<u8> {
    let mut c = Compress::new(Compression::new(level), framing == Framing::Zlib);
    let mut out = Vec::with_capacity(data.len() / 2 + 64);
    loop {
        let before_in = c.total_in() as usize;
        if out.capacity() - out.len() < 4096 {
            out.reserve(out.capacity().max(4096));
        }
        match c.compress_vec(&data[before_in..], &mut out, FlushCompress::Finish) {
            Ok(Status::StreamEnd) => break,
            Ok(_) => continue,
            // zlib-rs only fails on invalid parameters, which we never pass.
            Err(_) => break,
        }
    }
    out
}

fn zopfli(data: &[u8], framing: Framing) -> Option<Vec<u8>> {
    let iterations = match data.len() {
        // Extra iterations gain under 2% and cost little next to the fixed per-call work.
        0..=65_536 => 5,
        _ => 1,
    };
    let options = zopfli::Options {
        iteration_count: NonZeroU64::new(iterations)?,
        iterations_without_improvement: NonZeroU64::new(3)?,
        maximum_block_splits: 15,
    };
    let format = match framing {
        Framing::Zlib => zopfli::Format::Zlib,
        Framing::Raw => zopfli::Format::Deflate,
    };
    let mut out = Vec::with_capacity(data.len() / 2 + 64);
    zopfli::compress(options, format, data, &mut out).ok()?;
    Some(out)
}

/// Brotli at maximum quality, with the window sized to the data: a larger one only costs
/// memory and setup time on the many small streams of a PDF.
pub(crate) fn brotli(data: &[u8]) -> Vec<u8> {
    let window_bits = (usize::BITS - data.len().leading_zeros()).clamp(10, 24);
    let params = brotli::enc::BrotliEncoderParams {
        quality: 11,
        lgwin: window_bits as i32,
        size_hint: data.len(),
        ..brotli::enc::BrotliEncoderParams::default()
    };
    let mut out = Vec::with_capacity(data.len() / 2 + 64);
    // Reading from a slice and writing into a Vec cannot fail.
    let _ = brotli::BrotliCompress(&mut &data[..], &mut out, &params);
    out
}

/// Decodes Brotli data producing at most `limit` bytes.
pub(crate) fn unbrotli(data: &[u8], limit: usize) -> Result<Vec<u8>, InflateError> {
    use std::io::Read;
    let mut out = Vec::new();
    let reader = brotli::Decompressor::new(data, 1 << 16);
    reader.take(limit as u64 + 1).read_to_end(&mut out).map_err(|_| InflateError::Corrupt)?;
    if out.len() > limit {
        return Err(InflateError::Limit);
    }
    Ok(out)
}

/// Why an inflate stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InflateError {
    /// The output would exceed the caller's limit.
    Limit,
    /// The data is not valid deflate or ends before the end-of-stream marker.
    Corrupt,
}

/// Inflates `data` producing at most `limit` bytes. Zlib framing falls back to raw deflate when
/// the zlib header is missing, as some PDF writers omit it.
pub(crate) fn inflate(data: &[u8], framing: Framing, limit: usize) -> Result<Vec<u8>, InflateError> {
    match inflate_with(data, framing == Framing::Zlib, limit) {
        Err(InflateError::Corrupt) if framing == Framing::Zlib && !looks_like_zlib(data) => {
            inflate_with(data, false, limit)
        }
        other => other,
    }
}

fn looks_like_zlib(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] & 0x0F == 8 && (u16::from(data[0]) << 8 | u16::from(data[1])) % 31 == 0
}

fn inflate_with(data: &[u8], zlib: bool, limit: usize) -> Result<Vec<u8>, InflateError> {
    let mut d = Decompress::new(zlib);
    // One byte past the limit lets an exactly-sized stream reach its end marker.
    let cap_max = limit.saturating_add(1);
    let mut out: Vec<u8> = Vec::with_capacity(data.len().saturating_mul(3).clamp(256, cap_max.max(256)));
    loop {
        let consumed = d.total_in() as usize;
        if out.len() == out.capacity() {
            if out.len() >= cap_max {
                return Err(InflateError::Limit);
            }
            let grow = out.capacity().max(4096).min(cap_max - out.len()).max(1);
            out.reserve_exact(grow);
        }
        let produced_before = d.total_out();
        let status = d
            .decompress_vec(&data[consumed.min(data.len())..], &mut out, FlushDecompress::None)
            .map_err(|_| InflateError::Corrupt)?;
        if out.len() > limit {
            return Err(InflateError::Limit);
        }
        match status {
            Status::StreamEnd => return Ok(out),
            Status::Ok | Status::BufError => {
                let progressed = d.total_out() != produced_before || d.total_in() as usize != consumed;
                let input_done = d.total_in() as usize >= data.len();
                if !progressed && (input_done || out.len() < out.capacity()) {
                    return Err(InflateError::Corrupt);
                }
            }
        }
    }
}

/// CRC-32 (IEEE) as ZIP stores it.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        (0..200_000u32).map(|i| ((i * 7) % 251) as u8 ^ (i / 1000) as u8).collect()
    }

    #[test]
    fn roundtrips_both_framings() {
        let data = sample();
        for framing in [Framing::Zlib, Framing::Raw] {
            let mut budget = Budget::new();
            let z = compress(&data, framing, &mut budget);
            assert!(z.len() < data.len());
            assert_eq!(inflate(&z, framing, data.len()).unwrap(), data);
            let fast = zlib_rs(&data, framing, 9);
            assert_eq!(inflate(&fast, framing, data.len()).unwrap(), data);
        }
    }

    #[test]
    fn zopfli_within_budget_then_zlib() {
        let text: Vec<u8> = (0..400)
            .flat_map(|i| format!("BT /F1 12 Tf {} {} Td (Line {i}) Tj ET\n", i % 50, i % 700).into_bytes())
            .collect();
        let fast = zlib_rs(&text, Framing::Zlib, 9);
        let mut budget = Budget::new();
        let z = compress(&text, Framing::Zlib, &mut budget);
        assert!(z.len() < fast.len(), "{} vs {}", z.len(), fast.len());
        assert_eq!(inflate(&z, Framing::Zlib, usize::MAX).unwrap(), text);
        // The modelled cost of the first call leaves too little for a second one.
        assert_eq!(compress(&text, Framing::Zlib, &mut budget), fast);
        assert_eq!(compress(&text, Framing::Zlib, &mut Budget::none()), fast);
        // Too large for the whole budget: zlib-rs straight away.
        let big: Vec<u8> = text.iter().copied().cycle().take(200_000).collect();
        assert_eq!(compress(&big, Framing::Zlib, &mut Budget::new()), zlib_rs(&big, Framing::Zlib, 9));
    }

    #[test]
    fn inflate_limits_and_corruption() {
        let zeros = vec![0u8; 5_000_000];
        let bomb = zlib_rs(&zeros, Framing::Zlib, 9);
        assert_eq!(inflate(&bomb, Framing::Zlib, 1_000_000), Err(InflateError::Limit));
        assert_eq!(inflate(&bomb, Framing::Zlib, 5_000_000).unwrap().len(), 5_000_000);
        let truncated = &bomb[..bomb.len() / 2];
        assert_eq!(inflate(truncated, Framing::Zlib, usize::MAX), Err(InflateError::Corrupt));
        assert_eq!(inflate(b"garbage that is not deflate", Framing::Zlib, 1000), Err(InflateError::Corrupt));
        assert_eq!(inflate(&[], Framing::Raw, 10), Err(InflateError::Corrupt));
        let raw = zlib_rs(b"hello hello hello", Framing::Raw, 9);
        assert_eq!(inflate(&raw, Framing::Zlib, 100).unwrap(), b"hello hello hello");
    }

    #[test]
    fn brotli_roundtrip() {
        let data = sample();
        let b = brotli(&data);
        let mut out = Vec::new();
        brotli::BrotliDecompress(&mut &b[..], &mut out).unwrap();
        assert_eq!(out, data);
    }
}
