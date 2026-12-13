//! `Lighter.icns`, drawn by the same code as the Windows and Linux icons
//! (`crates/lighter-shell-win/src/art.rs`): the plated mark at 16 to 512 points,
//! at 1x and 2x, as PNG entries.

use std::io::Write;

#[allow(dead_code)]
#[path = "../../../crates/lighter-shell-win/src/art.rs"]
mod art;

/// The icon family: (OSType, size in points, scale). `ic10` is 512 pt at 2x (1024 px), while
/// `ic11` to `ic14` are the 2x versions of 16, 32, 128 and 256 pt, drawn with a two-pixel rim
/// rather than scaled up from the 1x images.
pub const ENTRIES: [(&[u8; 4], u32, u32); 10] = [
    (b"icp4", 16, 1),
    (b"icp5", 32, 1),
    (b"ic07", 128, 1),
    (b"ic08", 256, 1),
    (b"ic09", 512, 1),
    (b"ic10", 512, 2),
    (b"ic11", 16, 2),
    (b"ic12", 32, 2),
    (b"ic13", 128, 2),
    (b"ic14", 256, 2),
];

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(data).expect("compressing into memory");
    encoder.finish().expect("compressing into memory")
}

/// The whole `.icns` file: `icns`, the file length, then one `type, length, PNG` entry per
/// [`ENTRIES`] item (lengths big-endian and including their 8-byte headers).
pub fn lighter_icns() -> Vec<u8> {
    let mut body = Vec::new();
    for (kind, points, scale) in ENTRIES {
        let png = art::encode_png(&art::plated_mark(points, scale), &zlib);
        body.extend_from_slice(kind);
        body.extend_from_slice(&(8 + png.len() as u32).to_be_bytes());
        body.extend_from_slice(&png);
    }
    let mut file = b"icns".to_vec();
    file.extend_from_slice(&(8 + body.len() as u32).to_be_bytes());
    file.extend_from_slice(&body);
    file
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    /// The entries of an icns file as (type, data).
    fn entries(file: &[u8]) -> Vec<([u8; 4], &[u8])> {
        assert_eq!(&file[..4], b"icns");
        assert_eq!(u32::from_be_bytes(file[4..8].try_into().unwrap()) as usize, file.len());
        let mut out = Vec::new();
        let mut at = 8;
        while at < file.len() {
            let kind: [u8; 4] = file[at..at + 4].try_into().unwrap();
            let length = u32::from_be_bytes(file[at + 4..at + 8].try_into().unwrap()) as usize;
            out.push((kind, &file[at + 8..at + length]));
            at += length;
        }
        assert_eq!(at, file.len());
        out
    }

    /// Decodes the PNGs `art::encode_png` writes: one IDAT, filter type Sub on every row.
    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert_eq!(&png[24..29], &[8, 6, 0, 0, 0]);
        let idat_len = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        assert_eq!(&png[37..41], b"IDAT");
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(&png[41..41 + idat_len]).read_to_end(&mut raw).unwrap();
        let stride = width as usize * 4;
        let mut rgba = Vec::with_capacity(stride * height as usize);
        for row in raw.chunks_exact(stride + 1) {
            assert_eq!(row[0], 1);
            let start = rgba.len();
            for (i, &byte) in row[1..].iter().enumerate() {
                let left = if i >= 4 { rgba[start + i - 4] } else { 0 };
                rgba.push(byte.wrapping_add(left));
            }
        }
        (width, height, rgba)
    }

    #[test]
    fn every_size_macos_asks_for_is_a_png_of_the_plated_mark() {
        let file = lighter_icns();
        let entries = entries(&file);
        let kinds: Vec<&[u8]> = entries.iter().map(|(k, _)| &k[..]).collect();
        assert_eq!(
            kinds,
            [&b"icp4"[..], b"icp5", b"ic07", b"ic08", b"ic09", b"ic10", b"ic11", b"ic12", b"ic13", b"ic14"]
        );
        for ((_, png), (_, points, scale)) in entries.iter().zip(ENTRIES) {
            let pixels = points * scale;
            assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), pixels);
            assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), pixels);
            assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        }
        for index in [0, 6] {
            let (_, points, scale) = ENTRIES[index];
            let (width, height, rgba) = decode(entries[index].1);
            assert_eq!((width, height), (points * scale, points * scale));
            assert_eq!(rgba, art::plated_mark(points, scale).rgba);
        }
    }
}
