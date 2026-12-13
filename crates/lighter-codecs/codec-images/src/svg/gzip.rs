//! SVGZ: bounded gzip decoding and Zopfli re-encoding.

use std::io::Read;
use std::num::NonZeroU64;

use flate2::read::MultiGzDecoder;
use lighter_plugin_sdk::CodecError;

pub(crate) const MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Largest expansion accepted per compressed byte. Real SVG text rarely exceeds 20:1.
const MAX_RATIO: usize = 250;
/// Every input may expand to at least this much, whatever its compressed size.
const MIN_ALLOWANCE: usize = 16 << 20;

/// Decompresses a gzip stream, refusing to produce more than `max_ratio × input` (at least
/// 16 MiB) or `limit` bytes.
pub(crate) fn decompress(data: &[u8], limit: usize) -> Result<Vec<u8>, CodecError> {
    let allowance = data.len().saturating_mul(MAX_RATIO).max(MIN_ALLOWANCE).min(limit);
    let mut out = Vec::with_capacity(data.len().saturating_mul(4).min(allowance));
    let mut decoder = MultiGzDecoder::new(data).take(allowance as u64 + 1);
    decoder.read_to_end(&mut out).map_err(|e| CodecError::Corrupt(format!("damaged gzip stream in SVGZ: {e}")))?;
    if out.len() > allowance {
        return Err(CodecError::LimitExceeded(format!(
            "SVGZ expands beyond {} MB ({}:1 or more; decompression bomb guard)",
            allowance / 1_000_000,
            allowance / data.len().max(1)
        )));
    }
    Ok(out)
}

/// Decompresses as much of a (possibly truncated) gzip prefix as possible, up to `max` bytes.
pub(crate) fn decompress_prefix(data: &[u8], max: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(max);
    let mut decoder = MultiGzDecoder::new(data);
    let mut buf = [0u8; 1024];
    while out.len() < max {
        match decoder.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n.min(max - out.len())]),
        }
    }
    out
}

/// Gzip-compresses with Zopfli. `iterations` trades time for a few percent of size.
pub(crate) fn compress(data: &[u8], iterations: u64) -> Result<Vec<u8>, CodecError> {
    let options = zopfli::Options {
        iteration_count: NonZeroU64::new(iterations.max(1)).unwrap_or(NonZeroU64::MIN),
        ..Default::default()
    };
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    zopfli::compress(options, zopfli::Format::Gzip, data, &mut out)
        .map_err(|e| CodecError::Other(format!("zopfli compression failed: {e}")))?;
    Ok(out)
}

/// Gzip-compresses with the fast deflater at its best level, for inputs too large for Zopfli.
pub(crate) fn compress_fast(data: &[u8]) -> Result<Vec<u8>, CodecError> {
    use std::io::Write;
    let mut encoder =
        flate2::write::GzEncoder::new(Vec::with_capacity(data.len() / 3 + 64), flate2::Compression::best());
    encoder.write_all(data).map_err(|e| CodecError::Other(format!("gzip compression failed: {e}")))?;
    encoder.finish().map_err(|e| CodecError::Other(format!("gzip compression failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn roundtrip() {
        let text = b"<svg xmlns='http://www.w3.org/2000/svg'><rect width='10' height='10'/></svg>".repeat(20);
        let z = compress(&text, 5).unwrap();
        assert_eq!(&z[..2], &MAGIC);
        assert_eq!(decompress(&z, 1 << 30).unwrap(), text);
        assert!(z.len() <= gzip(&text).len());
    }

    #[test]
    fn bomb_and_damage() {
        let bomb = gzip(&vec![b' '; 40 << 20]);
        assert!(matches!(decompress(&bomb, 1 << 30), Err(CodecError::LimitExceeded(_))));
        let z = gzip(b"<svg/>");
        assert!(matches!(decompress(&z[..z.len() - 6], 1 << 30), Err(CodecError::Corrupt(_))));
        let mut bad_crc = z.clone();
        let n = bad_crc.len();
        bad_crc[n - 6] ^= 0xff;
        assert!(matches!(decompress(&bad_crc, 1 << 30), Err(CodecError::Corrupt(_))));
        assert_eq!(decompress_prefix(&z[..z.len() - 3], 100), b"<svg/>");
    }
}
