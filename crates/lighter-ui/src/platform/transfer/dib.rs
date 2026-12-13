//! Device-independent bitmaps to PNG (the Windows clipboard's CF_DIB and CF_DIBV5, BMP files on
//! X11 and Wayland), and straight-alpha BGRA pixels to a CF_DIBV5 for applications that paste
//! nothing but bitmaps. Every header (core, info, V4, V5), depth (1, 4, 8, 16, 24, 32),
//! compression (RGB, RLE4, RLE8, bit fields with or without alpha, embedded JPEG and PNG) and
//! row order is read; the PNG is written fast, since Lighter recompresses it anyway.

use super::{ClipboardImage, ImageFormat};

const BI_RGB: u32 = 0;
const BI_RLE8: u32 = 1;
const BI_RLE4: u32 = 2;
const BI_BITFIELDS: u32 = 3;
const BI_JPEG: u32 = 4;
const BI_PNG: u32 = 5;
const BI_ALPHABITFIELDS: u32 = 6;

/// Bitmaps above this many pixels are refused (256 Mpx is 1 GiB of RGBA).
const MAX_PIXELS: u64 = 1 << 28;

/// A BMP file (`BITMAPFILEHEADER` + DIB) as PNG.
#[cfg(any(test, not(target_os = "windows")))]
pub fn bmp_to_png(bmp: &[u8]) -> Result<ClipboardImage, &'static str> {
    if bmp.get(..2) != Some(b"BM") {
        return Err("not a BMP file");
    }
    let offset = u32_at(bmp, 10)? as usize;
    let pixels = offset.checked_sub(14).ok_or("pixel offset inside the file header")?;
    decode(&bmp[14..], Some(pixels))
}

/// A packed DIB (header, masks, palette, pixels: the CF_DIB/CF_DIBV5 layout) as PNG.
#[cfg(any(test, target_os = "windows"))]
pub fn dib_to_png(dib: &[u8]) -> Result<ClipboardImage, &'static str> {
    decode(dib, None)
}

/// A bottom-up 32-bit CF_DIBV5 with an alpha mask (sRGB) from top-down straight-alpha BGRA.
#[cfg(any(target_os = "windows", test))]
pub fn dibv5_from_bgra(width: u32, height: u32, bgra: &[u8]) -> Vec<u8> {
    let row = width as usize * 4;
    debug_assert_eq!(bgra.len(), row * height as usize);
    let mut out = Vec::with_capacity(124 + bgra.len());
    let le = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
    le(&mut out, 124); // bV5Size
    le(&mut out, width);
    le(&mut out, height); // positive: bottom-up, which every reader handles
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bit count
    le(&mut out, BI_BITFIELDS);
    le(&mut out, bgra.len() as u32); // size of the image
    le(&mut out, 2835); // 72 dpi
    le(&mut out, 2835);
    le(&mut out, 0); // colours used
    le(&mut out, 0); // colours important
    for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000] {
        le(&mut out, mask);
    }
    le(&mut out, u32::from_be_bytes(*b"sRGB")); // LCS_sRGB
    out.extend_from_slice(&[0; 36]); // endpoints (unused for sRGB)
    for _ in 0..3 {
        le(&mut out, 0); // gamma (unused for sRGB)
    }
    le(&mut out, 4); // LCS_GM_IMAGES
    le(&mut out, 0); // profile data
    le(&mut out, 0); // profile size
    le(&mut out, 0); // reserved
    debug_assert_eq!(out.len(), 124);
    for y in (0..height as usize).rev() {
        out.extend_from_slice(&bgra[y * row..(y + 1) * row]);
    }
    out
}

fn u16_at(b: &[u8], at: usize) -> Result<u16, &'static str> {
    b.get(at..at + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or("truncated bitmap")
}

fn u32_at(b: &[u8], at: usize) -> Result<u32, &'static str> {
    b.get(at..at + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or("truncated bitmap")
}

struct Layout {
    width: usize,
    height: usize,
    top_down: bool,
    bpp: u16,
    compression: u32,
    /// Red, green, blue, alpha.
    masks: [u32; 4],
    palette: Vec<[u8; 3]>,
    pixels: usize,
    image_size: usize,
}

fn layout(dib: &[u8], pixel_offset: Option<usize>) -> Result<Layout, &'static str> {
    let header = u32_at(dib, 0)? as usize;
    let (width, height, bpp, compression, colors_used) = match header {
        12 => (i64::from(u16_at(dib, 4)?), i64::from(u16_at(dib, 6)?), u16_at(dib, 10)?, BI_RGB, 0),
        40 | 52 | 56 | 108 | 124 => (
            i64::from(u32_at(dib, 4)? as i32),
            i64::from(u32_at(dib, 8)? as i32),
            u16_at(dib, 14)?,
            u32_at(dib, 16)?,
            u32_at(dib, 32)? as usize,
        ),
        _ => return Err("unsupported bitmap header"),
    };
    let image_size = if header == 12 { 0 } else { u32_at(dib, 20)? as usize };
    if width <= 0 || height == 0 {
        return Err("empty bitmap");
    }
    let top_down = height < 0;
    let (width, height) = (width as usize, height.unsigned_abs() as usize);
    if (width as u64) * (height as u64) > MAX_PIXELS {
        return Err("bitmap too large");
    }
    // Masks: inside V2+ headers, after a plain info header for the bit-field compressions.
    let mut masks = [0u32; 4];
    let mut after_header = header;
    if header >= 52 {
        for (i, m) in masks.iter_mut().enumerate().take(if header >= 56 { 4 } else { 3 }) {
            *m = u32_at(dib, 40 + 4 * i)?;
        }
    } else if header == 40 && matches!(compression, BI_BITFIELDS | BI_ALPHABITFIELDS) {
        let n = if compression == BI_ALPHABITFIELDS { 4 } else { 3 };
        for (i, m) in masks.iter_mut().enumerate().take(n) {
            *m = u32_at(dib, 40 + 4 * i)?;
        }
        after_header += 4 * n;
    }
    let entries = match bpp {
        // An embedded JPEG or PNG declares no depth of its own.
        _ if matches!(compression, BI_JPEG | BI_PNG) => 0,
        1 | 4 | 8 => {
            let max = 1usize << bpp;
            if colors_used == 0 { max } else { colors_used.min(max) }
        }
        // Deeper bitmaps may still carry a palette (an optimisation hint) that must be skipped.
        16 | 24 | 32 => colors_used.min(256),
        _ => return Err("unsupported bit depth"),
    };
    let entry = if header == 12 { 3 } else { 4 };
    let mut palette = Vec::with_capacity(entries);
    for i in 0..entries {
        let at = after_header + i * entry;
        let c = dib.get(at..at + 3).ok_or("truncated palette")?;
        palette.push([c[2], c[1], c[0]]);
    }
    let packed = after_header + entries * entry;
    let stride = (width * usize::from(bpp)).div_ceil(32) * 4;
    let pixels = match pixel_offset {
        Some(offset) => offset,
        // Some writers repeat a V4/V5 header's masks after it; skip the copy when it is there.
        None if header > 40
            && compression == BI_BITFIELDS
            && dib.len() >= packed + 12 + stride * height
            && (0..3).all(|i| u32_at(dib, packed + 4 * i).ok() == Some(masks[i])) =>
        {
            packed + 12
        }
        None => packed,
    };
    Ok(Layout { width, height, top_down, bpp, compression, masks, palette, pixels, image_size })
}

fn decode(dib: &[u8], pixel_offset: Option<usize>) -> Result<ClipboardImage, &'static str> {
    let l = layout(dib, pixel_offset)?;
    let data = dib.get(l.pixels..).ok_or("pixel data missing")?;
    match l.compression {
        BI_JPEG | BI_PNG => {
            let len = if l.image_size == 0 { data.len() } else { l.image_size.min(data.len()) };
            let format = if l.compression == BI_PNG { ImageFormat::Png } else { ImageFormat::Jpeg };
            return ClipboardImage::checked(format, data[..len].to_vec()).ok_or("embedded image is unreadable");
        }
        BI_RGB | BI_RLE8 | BI_RLE4 | BI_BITFIELDS | BI_ALPHABITFIELDS => {}
        _ => return Err("unsupported compression"),
    }
    let rgba = match (l.compression, l.bpp) {
        (BI_RLE8, 8) | (BI_RLE4, 4) => {
            if l.top_down {
                return Err("run-length bitmaps cannot be top-down");
            }
            let indices = rle(data, l.width, l.height, l.bpp == 4)?;
            paletted(&l, |x, y| indices[y * l.width + x])?
        }
        (BI_RGB, 1 | 4 | 8) => {
            let stride = (l.width * usize::from(l.bpp)).div_ceil(32) * 4;
            let row = rows(data, stride, &l)?;
            let bpp = usize::from(l.bpp);
            paletted(&l, |x, y| {
                let bit = x * bpp;
                let byte = row(y)[bit / 8];
                (byte >> (8 - bpp - bit % 8)) & ((1u16 << bpp) - 1) as u8
            })?
        }
        (BI_RGB, 24) => {
            let row = rows(data, (l.width * 3).div_ceil(4) * 4, &l)?;
            let mut out = Vec::with_capacity(l.width * l.height * 4);
            for y in 0..l.height {
                for px in row(y)[..l.width * 3].chunks_exact(3) {
                    out.extend_from_slice(&[px[2], px[1], px[0], 255]);
                }
            }
            out
        }
        (BI_RGB, 16) => masked(data, &l, [0x7C00, 0x03E0, 0x001F, 0])?,
        (BI_RGB, 32) => masked(data, &l, [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0])?,
        (BI_BITFIELDS | BI_ALPHABITFIELDS, 16 | 32) => masked(data, &l, l.masks)?,
        _ => return Err("unsupported bit depth for its compression"),
    };
    Ok(ClipboardImage { format: ImageFormat::Png, bytes: encode_png(l.width as u32, l.height as u32, &rgba)? })
}

/// Row `y` (top-down) of the pixel data.
fn rows<'a>(data: &'a [u8], stride: usize, l: &Layout) -> Result<impl Fn(usize) -> &'a [u8] + use<'a>, &'static str> {
    if data.len() < stride * l.height {
        return Err("truncated pixel data");
    }
    let (height, top_down) = (l.height, l.top_down);
    Ok(move |y: usize| {
        let row = if top_down { y } else { height - 1 - y };
        &data[row * stride..(row + 1) * stride]
    })
}

fn paletted(l: &Layout, index: impl Fn(usize, usize) -> u8) -> Result<Vec<u8>, &'static str> {
    if l.palette.is_empty() {
        return Err("paletted bitmap without a palette");
    }
    let mut out = Vec::with_capacity(l.width * l.height * 4);
    for y in 0..l.height {
        for x in 0..l.width {
            // Out-of-range indices (malformed files) take the last entry instead of failing.
            let c = l.palette[usize::from(index(x, y)).min(l.palette.len() - 1)];
            out.extend_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    Ok(out)
}

/// 16- and 32-bit pixels through channel masks. Without an alpha mask, a 32-bit bitmap's spare
/// byte is alpha when any pixel sets it (browsers and Office write alpha there); an alpha
/// channel that is zero everywhere means an opaque image whose writer left it unset.
fn masked(data: &[u8], l: &Layout, masks: [u32; 4]) -> Result<Vec<u8>, &'static str> {
    let bytes = usize::from(l.bpp / 8);
    let row = rows(data, (l.width * bytes).div_ceil(4) * 4, l)?;
    let mut alpha_mask = masks[3];
    if alpha_mask == 0 && l.bpp == 32 && (masks[0] | masks[1] | masks[2]) & 0xFF00_0000 == 0 {
        alpha_mask = 0xFF00_0000;
    }
    let channels = masks.map(Channel::new);
    let alpha = Channel::new(alpha_mask);
    let mut out = Vec::with_capacity(l.width * l.height * 4);
    let mut any_alpha = false;
    for y in 0..l.height {
        for px in row(y)[..l.width * bytes].chunks_exact(bytes) {
            let v = if bytes == 2 {
                u32::from(u16::from_le_bytes([px[0], px[1]]))
            } else {
                u32::from_le_bytes([px[0], px[1], px[2], px[3]])
            };
            let a = alpha.get(v);
            any_alpha |= a != 0;
            out.extend_from_slice(&[channels[0].get(v), channels[1].get(v), channels[2].get(v), a]);
        }
    }
    if alpha_mask == 0 || !any_alpha {
        out.chunks_exact_mut(4).for_each(|px| px[3] = 255);
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct Channel {
    mask: u32,
    shift: u32,
    max: u32,
}

impl Channel {
    fn new(mask: u32) -> Channel {
        let shift = if mask == 0 { 0 } else { mask.trailing_zeros() };
        let bits = (mask >> shift).trailing_ones();
        Channel { mask, shift, max: if bits >= 32 { u32::MAX } else { (1 << bits) - 1 } }
    }

    fn get(self, v: u32) -> u8 {
        if self.max == 0 {
            return 0;
        }
        let raw = u64::from((v & self.mask) >> self.shift);
        ((raw * 255 + u64::from(self.max) / 2) / u64::from(self.max)) as u8
    }
}

/// Palette indices (top-down) of an RLE8/RLE4 bitmap; pixels the runs skip stay index 0.
fn rle(data: &[u8], width: usize, height: usize, four: bool) -> Result<Vec<u8>, &'static str> {
    let mut out = vec![0u8; width * height];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    let mut put = |x: usize, y: usize, v: u8| {
        if x < width && y < height {
            out[(height - 1 - y) * width + x] = v;
        }
    };
    while let (Some(&count), Some(&value)) = (data.get(i), data.get(i + 1)) {
        i += 2;
        if count > 0 {
            for k in 0..usize::from(count) {
                let v = if four { if k % 2 == 0 { value >> 4 } else { value & 15 } } else { value };
                put(x + k, y, v);
            }
            x += usize::from(count);
            continue;
        }
        match value {
            0 => {
                x = 0;
                y += 1;
            }
            1 => break,
            2 => {
                let (dx, dy) = (data.get(i).ok_or("truncated delta")?, data.get(i + 1).ok_or("truncated delta")?);
                x += usize::from(*dx);
                y += usize::from(*dy);
                i += 2;
            }
            n => {
                let n = usize::from(n);
                let len = if four { n.div_ceil(2) } else { n };
                let run = data.get(i..i + len).ok_or("truncated run")?;
                for k in 0..n {
                    let v = if four { if k % 2 == 0 { run[k / 2] >> 4 } else { run[k / 2] & 15 } } else { run[k] };
                    put(x + k, y, v);
                }
                x += n;
                i += len + len % 2;
            }
        }
        if y >= height {
            break;
        }
    }
    Ok(out)
}

/// Fast PNG of top-down RGBA (RGB when every pixel is opaque).
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, &'static str> {
    let opaque = rgba.chunks_exact(4).all(|p| p[3] == 255);
    let rgb: Vec<u8>;
    let (color, data) = if opaque {
        rgb = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        (png::ColorType::Rgb, &rgb[..])
    } else {
        (png::ColorType::Rgba, rgba)
    };
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|_| "cannot write the PNG header")?;
    writer.write_image_data(data).map_err(|_| "cannot write the PNG data")?;
    writer.finish().map_err(|_| "cannot finish the PNG")?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes a PNG to (width, height, RGBA).
    fn pixels(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        buf.truncate(info.buffer_size());
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
            other => panic!("unexpected PNG colour type {other:?}"),
        };
        (info.width, info.height, rgba)
    }

    fn info_header(width: i32, height: i32, bpp: u16, compression: u32, colors: u32) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(&40u32.to_le_bytes());
        h.extend_from_slice(&width.to_le_bytes());
        h.extend_from_slice(&height.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&bpp.to_le_bytes());
        h.extend_from_slice(&compression.to_le_bytes());
        h.extend_from_slice(&[0; 12]); // size of image, resolution
        h.extend_from_slice(&colors.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    #[test]
    fn rgb24_bottom_up_with_row_padding() {
        // 3 x 2: bottom row first, each row padded from 9 to 12 bytes.
        let mut dib = info_header(3, 2, 24, BI_RGB, 0);
        dib.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0]); // bottom: blue green red
        dib.extend_from_slice(&[255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // top: white black black
        let img = dib_to_png(&dib).unwrap();
        assert_eq!(img.format, ImageFormat::Png);
        let (w, h, rgba) = pixels(&img.bytes);
        assert_eq!((w, h), (3, 2));
        let expected: Vec<u8> = [WHITE, [0, 0, 0, 255], [0, 0, 0, 255], BLUE, GREEN, RED].concat();
        assert_eq!(rgba, expected);
    }

    #[test]
    fn rgb32_alpha_follows_the_spare_byte() {
        let mut dib = info_header(2, -1, 32, BI_RGB, 0);
        dib.extend_from_slice(&[0, 0, 255, 128, 255, 0, 0, 255]);
        let (_, _, rgba) = pixels(&dib_to_png(&dib).unwrap().bytes);
        assert_eq!(rgba, [255, 0, 0, 128, 0, 0, 255, 255]);
        // All spare bytes zero: an opaque image.
        let mut dib = info_header(2, -1, 32, BI_RGB, 0);
        dib.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        let (_, _, rgba) = pixels(&dib_to_png(&dib).unwrap().bytes);
        assert_eq!(rgba, [RED, BLUE].concat());
    }

    #[test]
    fn palettes_and_bit_packing() {
        // 1 bpp, width 9 (two bytes per row, padded to four), top-down, black/white palette.
        let mut dib = info_header(9, -1, 1, BI_RGB, 2);
        dib.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 0]);
        dib.extend_from_slice(&[0b1010_0000, 0b1000_0000, 0, 0]);
        let (w, _, rgba) = pixels(&dib_to_png(&dib).unwrap().bytes);
        assert_eq!(w, 9);
        let white_at: Vec<usize> =
            rgba.chunks_exact(4).enumerate().filter(|(_, p)| p[0] == 255).map(|(i, _)| i).collect();
        assert_eq!(white_at, vec![0, 2, 8]);
        // 8 bpp with a three-entry palette, bottom-up.
        let mut dib = info_header(2, 2, 8, BI_RGB, 3);
        dib.extend_from_slice(&[0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0]);
        dib.extend_from_slice(&[0, 1, 0, 0, 2, 2, 0, 0]);
        let (_, _, rgba) = pixels(&dib_to_png(&dib).unwrap().bytes);
        assert_eq!(rgba, [BLUE, BLUE, RED, GREEN].concat());
    }

    #[test]
    fn run_length_encodings() {
        // RLE8, 4 x 3: run, delta, absolute run, end of line, end of bitmap.
        let mut dib = info_header(4, 3, 8, BI_RLE8, 2);
        dib.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 0]);
        dib.extend_from_slice(&[4, 1, 0, 0]); // bottom row: four whites
        dib.extend_from_slice(&[0, 2, 1, 0]); // delta: x + 1, same row (row 1)
        dib.extend_from_slice(&[0, 3, 1, 0, 1, 0]); // absolute: white black white (+ pad)
        dib.extend_from_slice(&[0, 0, 0, 1]); // end of line (top row left black), end of bitmap
        let (_, _, rgba) = pixels(&dib_to_png(&dib).unwrap().bytes);
        let lum: Vec<u8> = rgba.chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(lum, [0, 0, 0, 0, 0, 255, 0, 255, 255, 255, 255, 255]);
        // RLE4, 3 x 1: a run alternating nibbles.
        let mut dib = info_header(3, 1, 4, BI_RLE4, 2);
        dib.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 0]);
        dib.extend_from_slice(&[3, 0x10, 0, 1]);
        let (_, _, rgba) = pixels(&dib_to_png(&dib).unwrap().bytes);
        assert_eq!(rgba.chunks_exact(4).map(|p| p[0]).collect::<Vec<_>>(), [255, 0, 255]);
    }

    #[test]
    fn bit_fields_in_every_header_form() {
        // 16 bpp 5-6-5 after an info header.
        let mut dib = info_header(2, -1, 16, BI_BITFIELDS, 0);
        for m in [0xF800u32, 0x07E0, 0x001F] {
            dib.extend_from_slice(&m.to_le_bytes());
        }
        dib.extend_from_slice(&0xF800u16.to_le_bytes());
        dib.extend_from_slice(&0x07E0u16.to_le_bytes());
        let (_, _, rgba) = pixels(&dib_to_png(&dib).unwrap().bytes);
        assert_eq!(rgba, [RED, GREEN].concat());
        // The V5 header dibv5_from_bgra writes, with its alpha, and the repeated-masks quirk.
        let bgra = [255, 0, 0, 64, 0, 0, 255, 255, 0, 255, 0, 255, 255, 255, 255, 0];
        let v5 = dibv5_from_bgra(2, 2, &bgra);
        let (w, h, rgba) = pixels(&dib_to_png(&v5).unwrap().bytes);
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgba, [0, 0, 255, 64, 255, 0, 0, 255, 0, 255, 0, 255, 255, 255, 255, 0]);
        let mut quirk = v5[..124].to_vec();
        for m in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF] {
            quirk.extend_from_slice(&m.to_le_bytes());
        }
        quirk.extend_from_slice(&v5[124..]);
        assert_eq!(pixels(&dib_to_png(&quirk).unwrap().bytes).2, rgba);
    }

    #[test]
    fn bmp_files_and_embedded_images() {
        let mut dib = info_header(1, 1, 24, BI_RGB, 0);
        dib.extend_from_slice(&[0, 255, 0, 0]);
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&((14 + dib.len()) as u32).to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&(14u32 + 40).to_le_bytes());
        bmp.extend_from_slice(&dib);
        assert_eq!(pixels(&bmp_to_png(&bmp).unwrap().bytes).2, GREEN);
        let png = encode_png(1, 1, &RED).unwrap();
        let mut embedded = info_header(1, 1, 0, BI_PNG, 0);
        embedded.extend_from_slice(&png);
        let img = dib_to_png(&embedded).unwrap();
        assert_eq!((img.format, img.bytes), (ImageFormat::Png, png));
    }

    #[test]
    fn malformed_bitmaps_fail_cleanly() {
        assert!(dib_to_png(&[]).is_err());
        assert!(dib_to_png(&info_header(4, 4, 24, BI_RGB, 0)).is_err());
        assert!(dib_to_png(&info_header(0, 4, 24, BI_RGB, 0)).is_err());
        assert!(dib_to_png(&info_header(70000, 70000, 24, BI_RGB, 0)).is_err());
        assert!(dib_to_png(&info_header(1, -1, 8, BI_RLE8, 0)).is_err());
        assert!(bmp_to_png(b"BMxx").is_err());
    }
}
