//! PNG: oxipng lossless optimisation, and libimagequant palette quantisation in GPL builds.

use std::num::NonZeroU64;
use std::time::Duration;

use image::RgbaImage;
use lighter_plugin_sdk::CodecError;
use lighter_plugin_sdk::common::MetadataMode;
use oxipng::{BitDepth, ColorType, Deflater, Options, RGB16, RGBA8, RawImage, StripChunks};

use crate::container::png::{self as chunks, DISPLAY_CHUNKS};
use crate::decode::{PngDecoded, buffer};
use crate::meta::{Metadata, exif};
use crate::raster::Picture;

/// Ancillary chunks (type, payload) to write into an output PNG.
pub(crate) type Chunks = Vec<([u8; 4], Vec<u8>)>;
/// A palette (RGBA) and one index per pixel.
#[cfg(feature = "engine-gpl")]
pub(crate) type Quantized = (Vec<[u8; 4]>, Vec<u8>);

/// Zopfli gets through roughly 100 KB of filtered scanlines a second; above this the wait stops
/// being proportionate to its gain.
const ZOPFLI_MAX_RAW_BYTES: u64 = 2 << 20;
/// Zopfli only pays on highly redundant data (flat graphics, screenshots, line art), where it wins
/// several percent; on photographic content it gains well under 1% for 10-20× the time.
const ZOPFLI_MIN_RATIO: u64 = 4;
/// Hard stop for the reduction/filter trials of one image.
const TIMEOUT: Duration = Duration::from_secs(90);

/// oxipng preset 2 (default filter set, libdeflate level 11): every candidate and search probe.
pub(crate) fn options(visible_only: bool) -> Options {
    preset(2, visible_only)
}

fn preset(level: u8, visible_only: bool) -> Options {
    let mut o = Options::from_preset(level);
    o.strip = StripChunks::None;
    // Rewriting the colour of fully transparent pixels is invisible but not bit-exact.
    o.optimize_alpha = visible_only;
    o.scale_16 = false;
    o.fix_errors = false;
    o.timeout = Some(TIMEOUT);
    o.max_decompressed_size = Some(crate::limits::MAX_DECODE_BYTES);
    o
}

fn png_err(e: oxipng::PngError) -> CodecError {
    match e {
        oxipng::PngError::InflatedDataTooLong(_) => {
            CodecError::LimitExceeded("PNG image data exceeds the memory limit".into())
        }
        oxipng::PngError::C2PAMetadataPreventsChanges | oxipng::PngError::ChunkPreventsChanges(_) => {
            CodecError::Unsupported(
                "the PNG carries signed content credentials (C2PA) that any change would invalidate".into(),
            )
        }
        e @ (oxipng::PngError::ReadFailed(..)
        | oxipng::PngError::WriteFailed(..)
        | oxipng::PngError::Other(_)
        | oxipng::PngError::DeflatedDataTooLong(_)) => CodecError::Other(format!("PNG optimisation: {e}")),
        other => CodecError::Corrupt(format!("PNG: {other}")),
    }
}

/// Ancillary chunks of a source PNG to carry into the output. Strip keeps display chunks and the
/// orientation; Keep keeps every ancillary chunk. Structural chunks are rebuilt by oxipng.
pub(crate) fn carried_chunks(data: &[u8], mode: MetadataMode, meta: &Metadata) -> Result<Chunks, CodecError> {
    const STRUCTURAL: &[&[u8; 4]] = &[b"IHDR", b"PLTE", b"tRNS", b"IDAT", b"IEND", b"acTL", b"fcTL", b"fdAT"];
    let mut out = Vec::new();
    let mut exif_written = false;
    for c in chunks::chunks(data)? {
        if STRUCTURAL.contains(&&c.name) {
            continue;
        }
        let keep = match mode {
            MetadataMode::Keep => true,
            MetadataMode::Strip => DISPLAY_CHUNKS.contains(&&c.name),
        };
        if &c.name == b"eXIf" {
            if let Some(e) = meta.exif_for_output(mode, false) {
                out.push((*b"eXIf", e));
            }
            exif_written = true;
        } else if keep {
            out.push((c.name, c.data.to_vec()));
        }
    }
    if !exif_written && meta.orientation != 1 {
        out.push((*b"eXIf", exif::minimal(meta.orientation)));
    }
    Ok(out)
}

/// Metadata chunks for a PNG built from decoded pixels (conversions, quantisation).
pub(crate) fn metadata_chunks(
    meta: &Metadata,
    mode: MetadataMode,
    gray: bool,
    baked: bool,
) -> (Option<Vec<u8>>, Chunks) {
    let icc = meta.icc_for(if gray { 1 } else { 3 }).or_else(|| meta.icc_for(3)).map(<[u8]>::to_vec);
    let mut aux = Vec::new();
    if let Some(e) = meta.exif_for_output(mode, baked) {
        aux.push((*b"eXIf", e));
    }
    if let Some(x) = meta.xmp_for_output(mode) {
        aux.push((*b"iTXt", chunks::xmp_itxt(x)));
    }
    (icc, aux)
}

/// Lossless re-encode of a decoded still PNG at its own sample layout.
/// Optimises the stored samples of `dec` as they are; its raw samples are consumed.
pub(crate) fn optimize_decoded(dec: &mut PngDecoded, aux: Chunks, opts: &Options) -> Result<Vec<u8>, CodecError> {
    let (w, h) = (dec.picture.width(), dec.picture.height());
    let trns16 =
        |i: usize| dec.trns.as_deref().and_then(|t| t.get(i * 2..i * 2 + 2)).map(|b| u16::from_be_bytes([b[0], b[1]]));
    let color = match dec.color_type {
        png::ColorType::Grayscale => ColorType::Grayscale { transparent_shade: trns16(0) },
        png::ColorType::Rgb => ColorType::RGB {
            transparent_color: match (trns16(0), trns16(1), trns16(2)) {
                (Some(r), Some(g), Some(b)) => Some(RGB16::new(r, g, b)),
                _ => None,
            },
        },
        png::ColorType::Indexed => {
            let pal =
                dec.palette.as_deref().ok_or_else(|| CodecError::Corrupt("indexed PNG without a palette".into()))?;
            let alpha = dec.trns.as_deref().unwrap_or(&[]);
            let palette = pal
                .chunks_exact(3)
                .enumerate()
                .map(|(i, c)| RGBA8::new(c[0], c[1], c[2], alpha.get(i).copied().unwrap_or(255)))
                .collect();
            ColorType::Indexed { palette }
        }
        png::ColorType::GrayscaleAlpha => ColorType::GrayscaleAlpha,
        png::ColorType::Rgba => ColorType::RGBA,
    };
    let depth = match dec.bit_depth {
        png::BitDepth::One => BitDepth::One,
        png::BitDepth::Two => BitDepth::Two,
        png::BitDepth::Four => BitDepth::Four,
        png::BitDepth::Eight => BitDepth::Eight,
        png::BitDepth::Sixteen => BitDepth::Sixteen,
    };
    let mut raw = RawImage::new(w, h, color, depth, std::mem::take(&mut dec.raw)).map_err(png_err)?;
    for (name, data) in aux {
        raw.add_png_chunk(name, data);
    }
    raw.create_optimized_png(opts).map_err(png_err)
}

/// Lossless PNG of RGBA pixels (16-bit when `rgba16` is given and needs it).
pub(crate) fn encode_rgba(
    img: &RgbaImage,
    rgba16: Option<&[u16]>,
    icc: Option<&[u8]>,
    aux: Chunks,
    opts: &Options,
) -> Result<Vec<u8>, CodecError> {
    let (w, h) = img.dimensions();
    let mut raw = match rgba16.filter(|s| !crate::raster::is_8bit_exact(s)) {
        Some(s) => {
            let mut bytes = buffer::<u8>(s.len() * 2)?;
            for (o, v) in bytes.chunks_exact_mut(2).zip(s) {
                o.copy_from_slice(&v.to_be_bytes());
            }
            RawImage::new(w, h, ColorType::RGBA, BitDepth::Sixteen, bytes)
        }
        None => RawImage::new(w, h, ColorType::RGBA, BitDepth::Eight, img.as_raw().clone()),
    }
    .map_err(png_err)?;
    if let Some(icc) = icc {
        raw.add_icc_profile(icc);
    }
    for (name, data) in aux {
        raw.add_png_chunk(name, data);
    }
    raw.create_optimized_png(opts).map_err(png_err)
}

/// Palette PNG from quantised pixels.
#[cfg(feature = "engine-gpl")]
pub(crate) fn encode_indexed(
    w: u32,
    h: u32,
    palette: &[[u8; 4]],
    indices: Vec<u8>,
    icc: Option<&[u8]>,
    aux: Chunks,
    opts: &Options,
) -> Result<Vec<u8>, CodecError> {
    let palette = palette.iter().map(|c| RGBA8::new(c[0], c[1], c[2], c[3])).collect();
    let mut raw = RawImage::new(w, h, ColorType::Indexed { palette }, BitDepth::Eight, indices).map_err(png_err)?;
    if let Some(icc) = icc {
        raw.add_icc_profile(icc);
    }
    for (name, data) in aux {
        raw.add_png_chunk(name, data);
    }
    raw.create_optimized_png(opts).map_err(png_err)
}

/// Optimises an existing PNG/APNG stream (used for animations, which oxipng keeps intact).
pub(crate) fn optimize_stream(data: &[u8], opts: &Options) -> Result<Vec<u8>, CodecError> {
    oxipng::optimize_from_memory(data, opts).map_err(png_err)
}

/// The Aggressive pass over the chosen PNG: the exhaustive filter search (oxipng preset 4), with
/// Zopfli where it pays. Runs once, on the winner, rather than on every candidate. Returns `None`
/// when it found nothing smaller.
pub(crate) fn finish(data: &[u8], visible_only: bool) -> Result<Option<Vec<u8>>, CodecError> {
    let mut o = preset(4, visible_only);
    if let Some(raw) = chunks::raw_size(data)
        && raw <= ZOPFLI_MAX_RAW_BYTES
        && data.len() as u64 * ZOPFLI_MIN_RATIO <= raw
    {
        o.deflater = Deflater::Zopfli(oxipng::ZopfliOptions {
            iteration_count: NonZeroU64::new(15).expect("non-zero"),
            ..Default::default()
        });
    }
    let out = optimize_stream(data, &o)?;
    Ok((out.len() < data.len()).then_some(out))
}

/// Rebuilds a PNG keeping only `aux` as ancillary chunks (before optimising an APNG).
pub(crate) fn with_chunks(data: &[u8], aux: &[([u8; 4], Vec<u8>)]) -> Result<Vec<u8>, CodecError> {
    let all = chunks::chunks(data)?;
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(chunks::SIGNATURE);
    let after_palette = |n: &[u8; 4]| matches!(n, b"bKGD" | b"hIST");
    let (mut early_done, mut late_done) = (false, false);
    for c in &all {
        let structural =
            matches!(&c.name, b"IHDR" | b"PLTE" | b"tRNS" | b"IDAT" | b"IEND" | b"acTL" | b"fcTL" | b"fdAT");
        if !structural {
            continue;
        }
        if !early_done && &c.name != b"IHDR" {
            for (name, d) in aux.iter().filter(|(n, _)| !after_palette(n)) {
                chunks::write_chunk(&mut out, name, d);
            }
            early_done = true;
        }
        if !late_done && matches!(&c.name, b"IDAT" | b"fcTL") {
            for (name, d) in aux.iter().filter(|(n, _)| after_palette(n)) {
                chunks::write_chunk(&mut out, name, d);
            }
            late_done = true;
        }
        chunks::write_chunk(&mut out, &c.name, c.data);
    }
    Ok(out)
}

/// An iCCP chunk for `icc`.
pub(crate) fn iccp_chunk(icc: &[u8]) -> Result<([u8; 4], Vec<u8>), CodecError> {
    let mut body = b"ICC Profile\0\0".to_vec();
    body.extend_from_slice(&super::zlib(icc, 9)?);
    Ok((*b"iCCP", body))
}

/// An APNG of full-canvas frames (for conversions and rescaled animations).
pub(crate) fn encode_animation(
    pic: &Picture,
    icc: Option<&[u8]>,
    aux: &[([u8; 4], Vec<u8>)],
    opts: &Options,
) -> Result<Vec<u8>, CodecError> {
    let (w, h) = (pic.width(), pic.height());
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fastest);
        enc.set_animated(pic.frames.len() as u32, pic.loop_count)
            .map_err(|e| CodecError::Other(format!("APNG: {e}")))?;
        let mut writer = enc.write_header().map_err(|e| CodecError::Other(format!("APNG: {e}")))?;
        if let Some(icc) = icc {
            let (name, body) = iccp_chunk(icc)?;
            writer
                .write_chunk(png::chunk::ChunkType(name), &body)
                .map_err(|e| CodecError::Other(format!("APNG: {e}")))?;
        }
        for (name, data) in aux {
            writer
                .write_chunk(png::chunk::ChunkType(*name), data)
                .map_err(|e| CodecError::Other(format!("APNG: {e}")))?;
        }
        for f in &pic.frames {
            let delay = f.delay_ms.min(u32::from(u16::MAX)) as u16;
            writer.set_frame_delay(delay, 1000).map_err(|e| CodecError::Other(format!("APNG: {e}")))?;
            writer.write_image_data(f.rgba.as_raw()).map_err(|e| CodecError::Other(format!("APNG: {e}")))?;
        }
        writer.finish().map_err(|e| CodecError::Other(format!("APNG: {e}")))?;
    }
    optimize_stream(&out, opts)
}

/// Palette quantisation with libimagequant: (palette, indices), or `None` when the target
/// quality cannot be met with 256 colours.
#[cfg(feature = "engine-gpl")]
pub(crate) fn quantize(img: &RgbaImage, quality: u8, dither: f32) -> Result<Option<Quantized>, CodecError> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let pixels: Vec<imagequant::RGBA> =
        img.as_raw().chunks_exact(4).map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3])).collect();
    let mut attr = imagequant::new();
    attr.set_speed(4).map_err(liq)?;
    attr.set_quality(0, quality).map_err(liq)?;
    let mut image = attr.new_image(pixels, w, h, 0.0).map_err(liq)?;
    let mut result = match attr.quantize(&mut image) {
        Ok(r) => r,
        Err(imagequant::Error::QualityTooLow) => return Ok(None),
        Err(e) => return Err(liq(e)),
    };
    result.set_dithering_level(dither).map_err(liq)?;
    let (palette, indices) = result.remapped(&mut image).map_err(liq)?;
    Ok(Some((palette.iter().map(|c| [c.r, c.g, c.b, c.a]).collect(), indices)))
}

#[cfg(feature = "engine-gpl")]
fn liq(e: imagequant::Error) -> CodecError {
    match e {
        imagequant::Error::OutOfMemory => CodecError::LimitExceeded("not enough memory to quantise the image".into()),
        imagequant::Error::Aborted => CodecError::Cancelled,
        other => CodecError::Other(format!("libimagequant: {other}")),
    }
}

/// Expands palette indices to RGBA (for scoring a quantised candidate).
#[cfg(feature = "engine-gpl")]
pub(crate) fn expand_indexed(w: u32, h: u32, palette: &[[u8; 4]], indices: &[u8]) -> RgbaImage {
    let mut out = Vec::with_capacity(indices.len() * 4);
    for &i in indices {
        out.extend_from_slice(&palette.get(usize::from(i)).copied().unwrap_or([0, 0, 0, 0]));
    }
    RgbaImage::from_raw(w, h, out).expect("one pixel per index")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{DecodeOptions, decode_png};

    fn gradient(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| image::Rgba([(x * 255 / w) as u8, (y * 255 / h) as u8, 90, 255]))
    }

    #[test]
    fn lossless_reencode_is_bit_exact_and_smaller() {
        let img = gradient(300, 200);
        let mut naive = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut naive, 300, 200);
            enc.set_color(png::ColorType::Rgba);
            enc.set_compression(png::Compression::NoCompression);
            enc.write_header().unwrap().write_image_data(img.as_raw()).unwrap();
        }
        let mut dec = decode_png(&naive, DecodeOptions::FULL).unwrap();
        let out = optimize_decoded(&mut dec, Vec::new(), &options(false)).unwrap();
        assert!(out.len() < naive.len() / 4, "{} vs {}", out.len(), naive.len());
        let back = decode_png(&out, DecodeOptions::FULL).unwrap();
        assert_eq!(back.picture.first(), &img);
    }

    #[test]
    fn strip_keeps_icc_and_orientation_only() {
        let mut meta = Metadata::new();
        meta.set_exif(&crate::meta::tests::sample_exif(6));
        let mut src = Vec::new();
        chunks::write_chunk(&mut src, b"IHDR", &[0; 13]);
        let mut data = chunks::SIGNATURE.to_vec();
        data.extend_from_slice(&src);
        chunks::write_chunk(&mut data, b"iCCP", b"x\0\0abc");
        chunks::write_chunk(&mut data, b"tEXt", b"Comment\0hello");
        chunks::write_chunk(&mut data, b"eXIf", meta.exif.as_deref().unwrap());
        chunks::write_chunk(&mut data, b"IDAT", b"");
        chunks::write_chunk(&mut data, b"IEND", b"");
        let kept = carried_chunks(&data, MetadataMode::Strip, &meta).unwrap();
        let names: Vec<_> = kept.iter().map(|(n, _)| n).collect();
        assert_eq!(names, [b"iCCP", b"eXIf"]);
        assert!(exif::is_minimal(&kept[1].1));
        assert_eq!(exif::orientation(&kept[1].1), Some(6));
        let all = carried_chunks(&data, MetadataMode::Keep, &meta).unwrap();
        assert_eq!(all.len(), 3);
        assert!(exif::has_gps(&all[2].1));
    }

    #[cfg(feature = "engine-gpl")]
    #[test]
    fn quantisation_produces_a_palette() {
        let img = RgbaImage::from_fn(64, 64, |x, y| image::Rgba([(x / 8 * 30) as u8, (y / 8 * 30) as u8, 0, 255]));
        let (pal, idx) = quantize(&img, 100, 1.0).unwrap().unwrap();
        assert!(pal.len() <= 256);
        let back = expand_indexed(64, 64, &pal, &idx);
        assert!(crate::quality::ssimulacra2(&img, &back) > 90.0);
    }
}
