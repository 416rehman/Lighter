//! Raster helpers shared by the PDF image stage and package placement analysis: area-averaging
//! downsampling, photo/graphics classification, PNG row prediction, JPEG/PNG encoding and
//! header-only dimension probes.

use std::borrow::Cow;
use std::collections::HashSet;

use crate::limits::{MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS};

/// 8-bit interleaved samples: 1 (gray), 3 (RGB) or 4 (CMYK) channels.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Raster {
    pub width: u32,
    pub height: u32,
    pub channels: u8,
    pub data: Vec<u8>,
}

impl Raster {
    pub(crate) fn row_bytes(&self) -> usize {
        self.width as usize * usize::from(self.channels)
    }
}

/// True when a raster of this shape may be held in memory.
pub(crate) fn within_limits(width: u64, height: u64, bytes_per_pixel: f64) -> bool {
    let pixels = width.saturating_mul(height);
    width > 0 && height > 0 && pixels <= MAX_IMAGE_PIXELS && (pixels as f64 * bytes_per_pixel) <= MAX_IMAGE_BYTES as f64
}

/// Box-filter weights mapping `src` samples onto `dst` samples along one axis, in 1/65536ths.
fn axis_weights(src: u32, dst: u32) -> Vec<(u32, Vec<u32>)> {
    let scale = f64::from(src) / f64::from(dst);
    (0..dst)
        .map(|i| {
            let start = f64::from(i) * scale;
            let end = (f64::from(i) + 1.0) * scale;
            let first = start.floor() as u32;
            let last = (end.ceil() as u32).min(src).max(first + 1);
            let mut weights: Vec<u32> = (first..last)
                .map(|s| {
                    let lo = start.max(f64::from(s));
                    let hi = end.min(f64::from(s) + 1.0);
                    (((hi - lo).max(0.0) / scale) * 65536.0).round() as u32
                })
                .collect();
            let total: u32 = weights.iter().sum();
            if let Some(max) = weights.iter_mut().max() {
                *max = (*max + 65536).saturating_sub(total);
            }
            (first, weights)
        })
        .collect()
}

/// Area-averaging downsample. Every source pixel contributes to the output in proportion to its
/// covered area, which is the right filter for reductions (no aliasing, no ringing).
pub(crate) fn downsample(src: &Raster, width: u32, height: u32) -> Raster {
    let width = width.clamp(1, src.width);
    let height = height.clamp(1, src.height);
    let ch = usize::from(src.channels);
    if width == src.width && height == src.height {
        return src.clone();
    }
    let xw = axis_weights(src.width, width);
    let mut horizontal = vec![0u8; width as usize * ch * src.height as usize];
    let src_row = src.row_bytes();
    let mid_row = width as usize * ch;
    for (row_in, row_out) in src.data.chunks_exact(src_row).zip(horizontal.chunks_exact_mut(mid_row)) {
        for (x, (first, weights)) in xw.iter().enumerate() {
            for c in 0..ch {
                let mut acc = 0u32;
                for (k, w) in weights.iter().enumerate() {
                    acc += u32::from(row_in[(*first as usize + k) * ch + c]) * w;
                }
                row_out[x * ch + c] = ((acc + 32768) >> 16).min(255) as u8;
            }
        }
    }
    let yw = axis_weights(src.height, height);
    let mut out = vec![0u8; mid_row * height as usize];
    let mut acc = vec![0u32; mid_row];
    for (y, (first, weights)) in yw.iter().enumerate() {
        acc.iter_mut().for_each(|a| *a = 0);
        for (k, w) in weights.iter().enumerate() {
            let row = &horizontal[(*first as usize + k) * mid_row..][..mid_row];
            for (a, v) in acc.iter_mut().zip(row) {
                *a += u32::from(*v) * w;
            }
        }
        for (o, a) in out[y * mid_row..][..mid_row].iter_mut().zip(&acc) {
            *o = ((a + 32768) >> 16).min(255) as u8;
        }
    }
    Raster { width, height, channels: src.channels, data: out }
}

/// Photographic content (many colours, soft transitions) compresses far better as DCT; graphics,
/// text and screenshots (few colours or hard edges) must stay lossless.
pub(crate) fn is_photographic(r: &Raster) -> bool {
    let pixels = u64::from(r.width) * u64::from(r.height);
    if pixels < 4096 || r.width < 16 || r.height < 16 {
        return false;
    }
    let ch = usize::from(r.channels);
    let row = r.row_bytes();
    // Sample about 256k pixel pairs on a regular grid.
    let step_y = ((pixels / 262_144) as f64).sqrt().ceil().max(1.0) as usize;
    let step_x = step_y;
    let mut colours: HashSet<u32> = HashSet::with_capacity(4096);
    let mut pairs = 0u64;
    let mut hard = 0u64;
    let pixel = |y: usize, x: usize| -> u32 {
        let p = &r.data[y * row + x * ch..][..ch];
        p.iter().fold(0u32, |acc, &v| (acc << 8) | u32::from(v))
    };
    for y in (0..r.height as usize).step_by(step_y) {
        for x in (0..r.width as usize - 1).step_by(step_x) {
            let a = &r.data[y * row + x * ch..][..ch];
            let b = &r.data[y * row + (x + 1) * ch..][..ch];
            let diff = a.iter().zip(b).map(|(p, q)| p.abs_diff(*q)).max().unwrap_or(0);
            pairs += 1;
            if diff > 96 {
                hard += 1;
            }
            if colours.len() < 4096 {
                colours.insert(pixel(y, x));
            }
        }
    }
    let wanted = if ch == 1 { 96 } else { 1024 };
    pairs > 0 && colours.len() >= wanted && (hard as f64 / pairs as f64) < 0.03
}

/// PNG row filtering (predictors 10-15) with the minimum-sum-of-absolute-differences heuristic.
/// `bpp` is bytes per complete pixel, at least 1.
pub(crate) fn png_predict(data: &[u8], row_bytes: usize, bpp: usize) -> Vec<u8> {
    let rows = data.len().checked_div(row_bytes).unwrap_or(0);
    let mut out = Vec::with_capacity(rows * (row_bytes + 1));
    let zero = vec![0u8; row_bytes];
    let mut candidates: [Vec<u8>; 5] = std::array::from_fn(|_| vec![0u8; row_bytes]);
    for y in 0..rows {
        let cur = &data[y * row_bytes..][..row_bytes];
        let prev = if y == 0 { &zero[..] } else { &data[(y - 1) * row_bytes..][..row_bytes] };
        for i in 0..row_bytes {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let x = cur[i];
            candidates[0][i] = x;
            candidates[1][i] = x.wrapping_sub(a);
            candidates[2][i] = x.wrapping_sub(b);
            candidates[3][i] = x.wrapping_sub(((u16::from(a) + u16::from(b)) / 2) as u8);
            candidates[4][i] = x.wrapping_sub(paeth(a, b, c));
        }
        let score = |v: &[u8]| v.iter().map(|&b| u64::from((b as i8).unsigned_abs())).sum::<u64>();
        let best = (0..5).min_by_key(|&f| score(&candidates[f])).unwrap_or(0);
        out.push(best as u8);
        out.extend_from_slice(&candidates[best]);
    }
    out
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let pa = (p - i16::from(a)).abs();
    let pb = (p - i16::from(b)).abs();
    let pc = (p - i16::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// A fast lossless PNG of a gray or RGB raster, used only as an intermediate for the images
/// codec.
pub(crate) fn encode_png_intermediate(r: &Raster) -> Option<Vec<u8>> {
    let color = match r.channels {
        1 => png::ColorType::Grayscale,
        3 => png::ColorType::Rgb,
        _ => return None,
    };
    let mut out = Vec::with_capacity(r.data.len() / 2 + 1024);
    let mut encoder = png::Encoder::new(&mut out, r.width, r.height);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&r.data).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// Baseline JPEG with optimized Huffman tables. CMYK samples are written Adobe-style (inverted,
/// transform 0) so a decoder reads back exactly the samples given here.
pub(crate) fn encode_jpeg(r: &Raster, quality: u8) -> Option<Vec<u8>> {
    let width = u16::try_from(r.width).ok()?;
    let height = u16::try_from(r.height).ok()?;
    let mut out = Vec::with_capacity(r.data.len() / 8 + 1024);
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, quality.clamp(1, 100));
    encoder.set_optimized_huffman_tables(true);
    if r.channels == 4 {
        // Full-resolution CMYK: subsampling would blur the black plate that carries text.
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_1_1);
    }
    let result = match r.channels {
        1 => encoder.encode(&r.data, width, height, jpeg_encoder::ColorType::Luma),
        3 => encoder.encode(&r.data, width, height, jpeg_encoder::ColorType::Rgb),
        4 => {
            let inverted: Vec<u8> = r.data.iter().map(|v| 255 - v).collect();
            encoder.encode(&inverted, width, height, jpeg_encoder::ColorType::Cmyk)
        }
        _ => return None,
    };
    result.ok()?;
    Some(out)
}

/// Marker segments before the first scan (or the end of the data): `(marker, whole segment
/// range)`, or `None` when the header is malformed.
pub(crate) fn jpeg_segments(data: &[u8]) -> Option<Vec<(u8, std::ops::Range<usize>)>> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut out = Vec::new();
    let mut pos = 2;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            return None;
        }
        let marker = data[pos + 1];
        if marker == 0xFF {
            pos += 1;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return Some(out);
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            pos += 2;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([data[pos + 2], data[pos + 3]]));
        if len < 2 || pos + 2 + len > data.len() {
            return None;
        }
        out.push((marker, pos..pos + 2 + len));
        pos += 2 + len;
    }
    Some(out)
}

/// The JPEG without its Adobe APP14 segment.
pub(crate) fn without_adobe_marker(data: &[u8]) -> Vec<u8> {
    let Some(segments) = jpeg_segments(data) else { return data.to_vec() };
    let Some((_, range)) =
        segments.into_iter().find(|(m, r)| *m == 0xEE && data[r.start + 4..r.end].starts_with(b"Adobe"))
    else {
        return data.to_vec();
    };
    [&data[..range.start], &data[range.end..]].concat()
}

/// A TIFF structure (a TIFF file or an EXIF block) read from IFD0.
struct Tiff<'a> {
    data: &'a [u8],
    little: bool,
}

impl<'a> Tiff<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        let little = match data.get(..4)? {
            b"II*\0" => true,
            b"MM\0*" => false,
            _ => return None,
        };
        Some(Self { data, little })
    }

    fn u16_at(&self, o: usize) -> Option<u16> {
        let b = self.data.get(o..o.checked_add(2)?)?;
        Some(if self.little { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    }

    fn u32_at(&self, o: usize) -> Option<u32> {
        let b = self.data.get(o..o.checked_add(4)?)?;
        let b = [b[0], b[1], b[2], b[3]];
        Some(if self.little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }

    /// Offset of IFD0's entry for `tag`.
    fn entry(&self, tag: u16) -> Option<usize> {
        let ifd = usize::try_from(self.u32_at(4)?).ok()?;
        let count = usize::from(self.u16_at(ifd)?);
        (0..count).map(|i| ifd + 2 + i * 12).find(|&e| self.u16_at(e) == Some(tag))
    }

    /// The value of a SHORT or LONG `tag` with one value.
    fn value(&self, tag: u16) -> Option<u32> {
        let entry = self.entry(tag)?;
        match self.u16_at(entry + 2)? {
            3 => self.u16_at(entry + 8).map(u32::from),
            4 => self.u32_at(entry + 8),
            _ => None,
        }
    }
}

/// Orientation (tag 0x0112) in IFD0 of a TIFF-structured EXIF block: where its value is stored,
/// the value, and whether the block is little-endian.
pub(crate) fn tiff_orientation(tiff: &[u8]) -> Option<(usize, u16, bool)> {
    let tiff = Tiff::new(tiff)?;
    let entry = tiff.entry(0x0112)?;
    Some((entry + 8, tiff.u16_at(entry + 8)?, tiff.little))
}

/// The TIFF structure that records a picture's orientation: a TIFF file itself, or the EXIF
/// block of a JPEG (APP1), PNG (`eXIf`) or WebP (`EXIF`).
fn exif_block(data: &[u8]) -> Option<&[u8]> {
    if data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") {
        return Some(data);
    }
    if data.starts_with(&[0xFF, 0xD8]) {
        let (_, range) = jpeg_segments(data)?
            .into_iter()
            .find(|(m, r)| *m == 0xE1 && data[r.start + 4..r.end].starts_with(b"Exif\0\0"))?;
        return data.get(range.start + 10..range.end);
    }
    let be32 = |o: usize| data.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let le32 = |o: usize| data.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut at = 8;
        while let Some(len) = be32(at) {
            let body = at + 8..(at + 8).checked_add(len)?;
            match data.get(at + 4..at + 8)? {
                b"eXIf" => return data.get(body),
                b"IEND" => return None,
                _ => at = body.end.checked_add(4)?,
            }
        }
        return None;
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        let mut at = 12;
        while let Some(len) = le32(at + 4) {
            let body = at + 8..(at + 8).checked_add(len)?;
            if data.get(at..at + 4)? == b"EXIF" {
                let exif = data.get(body)?;
                return Some(exif.strip_prefix(b"Exif\0\0").unwrap_or(exif));
            }
            at = body.end.checked_add(len & 1)?;
        }
    }
    None
}

/// EXIF orientation (1-8) of a JPEG, PNG, WebP or TIFF picture; 1 when it records none.
pub(crate) fn orientation(data: &[u8]) -> u16 {
    exif_block(data).and_then(tiff_orientation).map(|(_, o, _)| o).filter(|o| (1..=8).contains(o)).unwrap_or(1)
}

/// Pixel size as displayed: [`image_dimensions`] turned a quarter when the EXIF orientation
/// says so (5-8). Document layouts size pictures as displayed.
pub(crate) fn shown_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let (w, h) = image_dimensions(data)?;
    Some(if orientation(data) >= 5 { (h, w) } else { (w, h) })
}

/// The JPEG with its EXIF orientation set to 1 (pixels as stored), for consumers that would
/// otherwise turn the pixels; unchanged when there is nothing to reset.
pub(crate) fn upright(data: &[u8]) -> Cow<'_, [u8]> {
    let found = jpeg_segments(data).and_then(|segments| {
        let (_, range) =
            segments.into_iter().find(|(m, r)| *m == 0xE1 && data[r.start + 4..r.end].starts_with(b"Exif\0\0"))?;
        let tiff = range.start + 10;
        tiff_orientation(&data[tiff..range.end]).map(|(at, value, little)| (tiff + at, value, little))
    });
    match found {
        Some((at, value, little)) if value != 1 => {
            let mut out = data.to_vec();
            out[at..at + 2].copy_from_slice(if little { &[1, 0] } else { &[0, 1] });
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(data),
    }
}

/// Header facts of a JPEG stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JpegInfo {
    pub width: u32,
    pub height: u32,
    pub components: u8,
    /// SOF marker (0xC0 baseline, 0xC1 extended, 0xC2 progressive, ...).
    pub sof: u8,
    /// Adobe APP14 colour transform, if the marker is present.
    pub adobe_transform: Option<u8>,
}

impl JpegInfo {
    /// The colour interpretation a PDF reader applies (DCTDecode without `/ColorTransform`).
    pub(crate) fn colour_model(&self) -> (u8, bool) {
        let transformed = match (self.components, self.adobe_transform) {
            (3, Some(t)) => t != 0,
            (3, None) => true,
            (4, Some(t)) => t == 2,
            _ => false,
        };
        (self.components, transformed)
    }

    /// Huffman-coded baseline, extended or progressive: what every PDF reader decodes.
    pub(crate) fn is_pdf_safe(&self) -> bool {
        matches!(self.sof, 0xC0..=0xC2)
    }
}

pub(crate) fn jpeg_info(data: &[u8]) -> Option<JpegInfo> {
    let mut adobe = None;
    let mut sof = None;
    for (marker, range) in jpeg_segments(data)? {
        let body = &data[range.start + 4..range.end];
        match marker {
            0xEE if body.starts_with(b"Adobe") && body.len() >= 12 => adobe = Some(body[11]),
            0xC0..=0xCF if marker != 0xC4 && marker != 0xC8 && marker != 0xCC => {
                if body.len() < 6 {
                    return None;
                }
                let height = u32::from(u16::from_be_bytes([body[1], body[2]]));
                let width = u32::from(u16::from_be_bytes([body[3], body[4]]));
                sof = Some((marker, width, height, body[5]));
            }
            _ => {}
        }
    }
    let (sof, width, height, components) = sof?;
    Some(JpegInfo { width, height, components, sof, adobe_transform: adobe })
}

/// Decodes a JPEG to its native samples (gray, RGB from YCbCr, or raw CMYK). YCCK is refused:
/// the decoder cannot hand back its raw CMYK samples.
pub(crate) fn decode_jpeg(data: &[u8]) -> Option<Raster> {
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let info = jpeg_info(data)?;
    let channels: u8 = match info.components {
        1 => 1,
        3 => 3,
        4 if info.adobe_transform != Some(2) => 4,
        _ => return None,
    };
    if !within_limits(u64::from(info.width), u64::from(info.height), f64::from(channels)) {
        return None;
    }
    let out_space = match channels {
        1 => ColorSpace::Luma,
        3 => ColorSpace::RGB,
        _ => ColorSpace::CMYK,
    };
    let options = DecoderOptions::new_safe()
        .set_max_width(info.width as usize)
        .set_max_height(info.height as usize)
        .set_strict_mode(false)
        .jpeg_set_out_colorspace(out_space);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), options);
    decoder.decode_headers().ok()?;
    let (w, h) = decoder.info().map(|i| (u32::from(i.width), u32::from(i.height)))?;
    let size = decoder.output_buffer_size()?;
    if size != w as usize * h as usize * usize::from(channels) {
        return None;
    }
    let mut out = vec![0u8; size];
    // The decoder panics on some valid files (subsampled CMYK); a panic is a failed decode here.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decoder.decode_into(&mut out))).ok()?.ok()?;
    Some(Raster { width: w, height: h, channels, data: out })
}

/// Stored pixel dimensions from a PNG, JPEG, GIF, BMP, WebP or TIFF header, without decoding.
pub(crate) fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let be32 = |o: usize| data.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let le16 = |o: usize| data.get(o..o + 2).map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])));
    let le32 = |o: usize| data.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if data.starts_with(b"\x89PNG\r\n\x1a\n") && data.get(12..16) == Some(b"IHDR") {
        return Some((be32(16)?, be32(20)?));
    }
    if data.starts_with(&[0xFF, 0xD8]) {
        return jpeg_info(data).map(|i| (i.width, i.height));
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if data.starts_with(b"BM") {
        let w = le32(18)? as i32;
        let h = le32(22)? as i32;
        return Some((w.unsigned_abs(), h.unsigned_abs()));
    }
    if let Some(tiff) = Tiff::new(data) {
        return Some((tiff.value(0x0100)?, tiff.value(0x0101)?)).filter(|&(w, h)| w > 0 && h > 0);
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        return match data.get(12..16)? {
            b"VP8 " => Some((le16(26)? & 0x3FFF, le16(28)? & 0x3FFF)),
            b"VP8L" => {
                let b = le32(21)?;
                Some(((b & 0x3FFF) + 1, ((b >> 14) & 0x3FFF) + 1))
            }
            b"VP8X" => {
                let w = le32(24)? & 0xFF_FFFF;
                let h = le32(27)? & 0xFF_FFFF;
                Some((w + 1, h + 1))
            }
            _ => None,
        };
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A smooth photographic-like gradient with noise.
    pub(crate) fn photo(width: u32, height: u32, channels: u8) -> Raster {
        let mut data = Vec::with_capacity((width * height) as usize * usize::from(channels));
        let mut seed = 12345u32;
        for y in 0..height {
            for x in 0..width {
                for c in 0..channels {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    let noise = (seed >> 16) % 9;
                    let fx = f64::from(x) / f64::from(width);
                    let fy = f64::from(y) / f64::from(height);
                    let v = 128.0 + 90.0 * ((fx * 6.0 + f64::from(c)).sin() * (fy * 4.0).cos()) + f64::from(noise);
                    data.push(v.clamp(0.0, 255.0) as u8);
                }
            }
        }
        Raster { width, height, channels, data }
    }

    /// Black text-like bars on white.
    pub(crate) fn graphic(width: u32, height: u32) -> Raster {
        let data = (0..height)
            .flat_map(|y| (0..width).flat_map(move |x| if (x / 7 + y / 11) % 3 == 0 { [0u8; 3] } else { [255u8; 3] }))
            .collect();
        Raster { width, height, channels: 3, data }
    }

    #[test]
    fn downsample_preserves_mean_and_shape() {
        let src = photo(300, 200, 3);
        let out = downsample(&src, 100, 67);
        assert_eq!((out.width, out.height, out.data.len()), (100, 67, 100 * 67 * 3));
        let mean = |r: &Raster| r.data.iter().map(|&v| f64::from(v)).sum::<f64>() / r.data.len() as f64;
        assert!((mean(&src) - mean(&out)).abs() < 1.5);
        let flat = Raster { width: 10, height: 10, channels: 1, data: vec![77; 100] };
        assert!(downsample(&flat, 3, 7).data.iter().all(|&v| v == 77));
        assert_eq!(downsample(&flat, 50, 50), flat);
    }

    #[test]
    fn classification() {
        assert!(is_photographic(&photo(256, 256, 3)));
        assert!(!is_photographic(&graphic(256, 256)));
        assert!(!is_photographic(&photo(20, 20, 3)));
    }

    #[test]
    fn png_predict_roundtrip_with_inverse() {
        let src = photo(37, 21, 3);
        let predicted = png_predict(&src.data, src.row_bytes(), 3);
        assert_eq!(predicted.len(), (src.row_bytes() + 1) * 21);
        let restored = crate::pdf::filters::unpredict_png(&predicted, src.row_bytes(), 3).unwrap();
        assert_eq!(restored, src.data);
    }

    #[test]
    fn subsampled_cmyk_never_panics() {
        let src = photo(150, 100, 4);
        let mut jpeg = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 75);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_2);
        encoder.encode(&src.data, 150, 100, jpeg_encoder::ColorType::Cmyk).unwrap();
        // zune-jpeg 0.5 panics on these; the decode must fail cleanly instead.
        let _ = decode_jpeg(&jpeg);
        let ours = encode_jpeg(&src, 75).unwrap();
        assert!(decode_jpeg(&ours).is_some());
    }

    #[test]
    fn jpeg_roundtrip_and_info() {
        for channels in [1u8, 3, 4] {
            let src = photo(64, 48, channels);
            let jpeg = encode_jpeg(&src, 90).unwrap();
            let info = jpeg_info(&jpeg).unwrap();
            assert_eq!((info.width, info.height, info.components), (64, 48, channels));
            assert!(info.is_pdf_safe());
            let back = decode_jpeg(&jpeg).unwrap();
            assert_eq!((back.width, back.height, back.channels), (64, 48, channels));
            let err: f64 = src.data.iter().zip(&back.data).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>()
                / src.data.len() as f64;
            assert!(err < 6.0, "channels {channels}: mean error {err}");
            assert_eq!(image_dimensions(&jpeg), Some((64, 48)));
        }
        assert!(decode_jpeg(b"\xFF\xD8\xFF\xC0garbage").is_none());
        assert!(jpeg_info(b"not a jpeg").is_none());
    }

    #[test]
    fn orientation_reset_and_adobe_marker_removal() {
        let jpeg = encode_jpeg(&photo(16, 8, 3), 90).unwrap();
        for (tiff, little) in [
            (b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec(), true),
            (b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0".to_vec(), false),
        ] {
            assert_eq!(tiff_orientation(&tiff).map(|(_, o, l)| (o, l)), Some((6, little)));
            let mut app1 = vec![0xFF, 0xE1];
            app1.extend_from_slice(&u16::try_from(tiff.len() + 8).unwrap().to_be_bytes());
            app1.extend_from_slice(b"Exif\0\0");
            app1.extend_from_slice(&tiff);
            let rotated = [&jpeg[..2], &app1, &jpeg[2..]].concat();
            let fixed = upright(&rotated);
            assert_eq!(fixed.len(), rotated.len());
            let segment = &fixed[2 + 4 + 6..2 + app1.len()];
            assert_eq!(tiff_orientation(segment).map(|(_, o, _)| o), Some(1));
            assert!(matches!(upright(&fixed), Cow::Borrowed(_)), "nothing left to reset");
        }
        let cmyk = encode_jpeg(&photo(16, 8, 4), 90).unwrap();
        assert!(jpeg_info(&cmyk).unwrap().adobe_transform.is_some());
        let bare = without_adobe_marker(&cmyk);
        let info = jpeg_info(&bare).unwrap();
        assert_eq!((info.components, info.adobe_transform), (4, None));
        assert_eq!(decode_jpeg(&bare).unwrap().data, decode_jpeg(&cmyk).unwrap().data);
    }

    #[test]
    fn dimensions_of_png() {
        let png = encode_png_intermediate(&photo(31, 17, 3)).unwrap();
        assert_eq!(image_dimensions(&png), Some((31, 17)));
        assert_eq!(image_dimensions(b"GIF89a\x10\x00\x20\x00"), Some((16, 32)));
        assert_eq!(image_dimensions(b"nothing"), None);
    }

    /// A big-endian TIFF IFD0 with `entries` of `(tag, type, value)`.
    fn tiff(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        let mut t = b"MM\0*\0\0\0\x08".to_vec();
        t.extend_from_slice(&u16::try_from(entries.len()).unwrap().to_be_bytes());
        for &(tag, kind, value) in entries {
            t.extend_from_slice(&tag.to_be_bytes());
            t.extend_from_slice(&kind.to_be_bytes());
            t.extend_from_slice(&1u32.to_be_bytes());
            match kind {
                3 => t.extend_from_slice(&[(value >> 8) as u8, value as u8, 0, 0]),
                _ => t.extend_from_slice(&value.to_be_bytes()),
            }
        }
        t.extend_from_slice(&[0; 4]);
        t
    }

    #[test]
    fn displayed_size_follows_the_orientation_of_every_format() {
        let exif = tiff(&[(0x0112, 3, 6)]);
        // JPEG: APP1 Exif.
        let jpeg = encode_jpeg(&photo(40, 30, 3), 90).unwrap();
        let mut app1 = vec![0xFF, 0xE1];
        app1.extend_from_slice(&u16::try_from(exif.len() + 8).unwrap().to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&exif);
        let tagged = [&jpeg[..2], &app1, &jpeg[2..]].concat();
        assert_eq!((orientation(&tagged), shown_dimensions(&tagged)), (6, Some((30, 40))));
        assert_eq!((orientation(&jpeg), shown_dimensions(&jpeg)), (1, Some((40, 30))));
        assert_eq!(orientation(&upright(&tagged)), 1);

        // PNG: an eXIf chunk after IHDR.
        let png = encode_png_intermediate(&photo(40, 30, 3)).unwrap();
        let mut chunk = u32::try_from(exif.len()).unwrap().to_be_bytes().to_vec();
        chunk.extend_from_slice(b"eXIf");
        chunk.extend_from_slice(&exif);
        chunk.extend_from_slice(&[0; 4]);
        let tagged = [&png[..33], &chunk, &png[33..]].concat();
        assert_eq!(shown_dimensions(&tagged), Some((30, 40)));

        // WebP: an EXIF chunk (some writers keep the JPEG-style prefix) in an extended file.
        let mut vp8x = b"VP8X\x0a\0\0\0\x08\0\0\0".to_vec();
        vp8x.extend_from_slice(&[39, 0, 0, 29, 0, 0]);
        let mut exif_chunk = b"EXIF".to_vec();
        let body = [b"Exif\0\0".as_slice(), &exif].concat();
        exif_chunk.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
        exif_chunk.extend_from_slice(&body);
        let chunks = [vp8x, exif_chunk].concat();
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&u32::try_from(chunks.len() + 4).unwrap().to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(&chunks);
        assert_eq!((image_dimensions(&webp), shown_dimensions(&webp)), (Some((40, 30)), Some((30, 40))));

        // TIFF: size and orientation in IFD0, SHORT or LONG.
        let file = tiff(&[(0x0100, 4, 4000), (0x0101, 3, 3000), (0x0112, 3, 8)]);
        assert_eq!((image_dimensions(&file), shown_dimensions(&file)), (Some((4000, 3000)), Some((3000, 4000))));
        assert_eq!(image_dimensions(&tiff(&[(0x0100, 4, 4000)])), None);
        // Out-of-range values and damaged blocks read as upright.
        assert_eq!(orientation(&tiff(&[(0x0112, 3, 9)])), 1);
        assert_eq!(orientation(b"MM\0*\xff\xff\xff\xff"), 1);
    }
}
