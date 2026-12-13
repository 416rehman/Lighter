//! Smallest uncompressed BMP for an image: 1/4/8-bit palettes when the colours fit, 24-bit
//! when opaque, 32-bit with an alpha mask otherwise. Every reader handles these variants.

use image::RgbaImage;

use crate::raster;

pub(crate) fn encode(img: &RgbaImage) -> Vec<u8> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let alpha = raster::has_alpha(img);
    if !alpha && let Some(palette) = palette(img, 256) {
        let bits = match palette.len() {
            0..=2 => 1,
            3..=16 => 4,
            _ => 8,
        };
        return indexed(img, &palette, bits);
    }
    let (bpp, header_len) = if alpha { (32usize, 108usize) } else { (24usize, 40usize) };
    let stride = (w * bpp / 8).div_ceil(4) * 4;
    let pixel_offset = 14 + header_len;
    let mut out = Vec::with_capacity(pixel_offset + stride * h);
    file_header(&mut out, pixel_offset + stride * h, pixel_offset);
    info_header(&mut out, header_len, w, h, bpp as u16, if alpha { 3 } else { 0 }, stride * h, 0);
    if alpha {
        // BI_BITFIELDS masks for BGRA, then LCS_sRGB and zeroed endpoints/gamma.
        for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000] {
            out.extend_from_slice(&mask.to_le_bytes());
        }
        out.extend_from_slice(b"BGRs");
        out.extend_from_slice(&[0u8; 48]);
    }
    let raw = img.as_raw();
    for y in (0..h).rev() {
        let row = &raw[y * w * 4..(y + 1) * w * 4];
        let start = out.len();
        for p in row.chunks_exact(4) {
            out.extend_from_slice(&[p[2], p[1], p[0]]);
            if alpha {
                out.push(p[3]);
            }
        }
        out.resize(start + stride, 0);
    }
    out
}

fn palette(img: &RgbaImage, limit: usize) -> Option<Vec<[u8; 3]>> {
    let mut colors: Vec<[u8; 3]> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for p in img.as_raw().chunks_exact(4) {
        let c = [p[0], p[1], p[2]];
        if seen.insert(c) {
            if colors.len() == limit {
                return None;
            }
            colors.push(c);
        }
    }
    colors.sort_unstable();
    Some(colors)
}

fn indexed(img: &RgbaImage, palette: &[[u8; 3]], bits: usize) -> Vec<u8> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let stride = (w * bits).div_ceil(32) * 4;
    let pixel_offset = 14 + 40 + palette.len() * 4;
    let mut out = Vec::with_capacity(pixel_offset + stride * h);
    file_header(&mut out, pixel_offset + stride * h, pixel_offset);
    info_header(&mut out, 40, w, h, bits as u16, 0, stride * h, palette.len() as u32);
    for c in palette {
        out.extend_from_slice(&[c[2], c[1], c[0], 0]);
    }
    let index: std::collections::HashMap<[u8; 3], u8> =
        palette.iter().enumerate().map(|(i, c)| (*c, i as u8)).collect();
    let raw = img.as_raw();
    let per_byte = 8 / bits;
    for y in (0..h).rev() {
        let mut row = vec![0u8; stride];
        for x in 0..w {
            let p = &raw[(y * w + x) * 4..(y * w + x) * 4 + 3];
            let i = index[&[p[0], p[1], p[2]]];
            let shift = (per_byte - 1 - x % per_byte) * bits;
            row[x / per_byte] |= i << shift;
        }
        out.extend_from_slice(&row);
    }
    out
}

fn file_header(out: &mut Vec<u8>, file_len: usize, pixel_offset: usize) {
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_len as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(pixel_offset as u32).to_le_bytes());
}

#[allow(clippy::too_many_arguments)]
fn info_header(
    out: &mut Vec<u8>,
    len: usize,
    w: usize,
    h: usize,
    bpp: u16,
    compression: u32,
    size: usize,
    colors: u32,
) {
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&bpp.to_le_bytes());
    out.extend_from_slice(&compression.to_le_bytes());
    out.extend_from_slice(&(size as u32).to_le_bytes());
    // 2835 px/m = 72 dpi.
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&colors.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(data: &[u8]) -> RgbaImage {
        image::load_from_memory_with_format(data, image::ImageFormat::Bmp).unwrap().to_rgba8()
    }

    #[test]
    fn every_variant_round_trips() {
        let two = RgbaImage::from_fn(13, 5, |x, y| {
            if (x + y) % 2 == 0 { image::Rgba([0, 0, 0, 255]) } else { image::Rgba([255, 255, 255, 255]) }
        });
        let sixteen = RgbaImage::from_fn(9, 7, |x, y| image::Rgba([(x * 16) as u8, (y % 2 * 100) as u8, 3, 255]));
        let many = RgbaImage::from_fn(31, 3, |x, y| image::Rgba([x as u8 * 8, y as u8 * 80, (x * y) as u8, 255]));
        let photo =
            RgbaImage::from_fn(30, 30, |x, y| image::Rgba([(x * 7 + y) as u8, (y * 9) as u8, (x * y) as u8, 255]));
        let alpha = RgbaImage::from_fn(7, 6, |x, y| image::Rgba([x as u8, y as u8, 9, (x * 30) as u8]));
        for img in [two, sixteen, many, photo, alpha] {
            let bmp = encode(&img);
            assert_eq!(decode(&bmp), img);
        }
    }
}
