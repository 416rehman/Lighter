//! AVIF: encoding with ravif (rav1e) and decoding with rav1d, with HEIF item handling (grids,
//! alpha planes, clean aperture, rotation and mirroring) done here.

use std::mem::MaybeUninit;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};

use image::RgbaImage;
use lighter_plugin_sdk::CodecError;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dLogger, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_MC_BT470BG, DAV1D_MC_BT601, DAV1D_MC_BT709, DAV1D_MC_BT2020_CL, DAV1D_MC_BT2020_NCL, DAV1D_MC_FCC,
    DAV1D_MC_IDENTITY, DAV1D_MC_SMPTE240, DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture, dav1d_open,
    dav1d_picture_unref, dav1d_send_data,
};

use crate::container::{self, heif::Heif};
use crate::decode::buffer;
use crate::limits;
use crate::meta::Metadata;
use crate::raster::Picture;

/// Decoded planes of one coded item, normalised to 16 bits per sample.
struct Plane16 {
    width: u32,
    height: u32,
    /// 1 (gray) or 3 (RGB) samples per pixel.
    channels: usize,
    samples: Vec<u16>,
    bit_depth: u8,
}

struct Decoder {
    ctx: Option<Dav1dContext>,
}

impl Decoder {
    /// A decoder on `threads` threads that refuses frames above `max_pixels`.
    fn new(threads: usize, max_pixels: u64) -> Result<Self, CodecError> {
        let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
        // SAFETY: dav1d_default_settings writes a complete settings value.
        let mut settings = unsafe {
            dav1d_default_settings(NonNull::from(&mut settings).cast());
            settings.assume_init()
        };
        settings.n_threads = threads.clamp(1, 8) as _;
        settings.max_frame_delay = 1;
        settings.apply_grain = 1;
        settings.frame_size_limit = max_pixels.clamp(1, limits::MAX_PIXELS) as _;
        // Malformed input is reported through the result, not printed to stderr.
        // SAFETY: without a callback the logger is never invoked.
        settings.logger = unsafe { Dav1dLogger::new(None, None) };
        let mut ctx = None;
        // SAFETY: both pointers are valid for the call.
        let res = unsafe { dav1d_open(Some(NonNull::from(&mut ctx)), Some(NonNull::from(&mut settings))) };
        if res.0 != 0 {
            return Err(CodecError::Other(format!("AV1 decoder could not start (error {})", res.0)));
        }
        Ok(Self { ctx })
    }

    /// Decodes one AV1 temporal unit; returns the last (complete) picture.
    fn decode(&mut self, obus: &[u8]) -> Result<OwnedPicture, CodecError> {
        let ctx = self.ctx.ok_or_else(|| CodecError::Other("AV1 decoder is closed".into()))?;
        let mut data = Dav1dData::default();
        let mut last: Option<OwnedPicture> = None;
        // SAFETY: data_create allocates `len` bytes owned by `data`; we fill them before sending.
        let buf = unsafe { dav1d_data_create(Some(NonNull::from(&mut data)), obus.len()) };
        if buf.is_null() {
            return Err(CodecError::LimitExceeded("not enough memory for the AV1 bitstream".into()));
        }
        // SAFETY: buf has room for obus.len() bytes.
        unsafe { ptr::copy_nonoverlapping(obus.as_ptr(), buf, obus.len()) };
        let sent = loop {
            // SAFETY: ctx is open; data is a valid Dav1dData.
            let res = unsafe { dav1d_send_data(Some(ctx), Some(NonNull::from(&mut data))) };
            if res.0 == 0 {
                break Ok(());
            }
            let mut pending = Dav1dPicture::default();
            // SAFETY: as above; pending receives a picture reference on success.
            let drained = unsafe { dav1d_get_picture(Some(ctx), Some(NonNull::from(&mut pending))) };
            if drained.0 != 0 {
                // SAFETY: unref of an empty picture is a no-op.
                unsafe { dav1d_picture_unref(Some(NonNull::from(&mut pending))) };
                break Err(CodecError::Corrupt(format!("AV1 bitstream rejected (error {})", res.0)));
            }
            last = Some(OwnedPicture(pending));
        };
        // SAFETY: releases our reference to the input buffer.
        unsafe { dav1d_data_unref(Some(NonNull::from(&mut data))) };
        sent?;
        loop {
            let mut pic = Dav1dPicture::default();
            // SAFETY: ctx is open.
            let res = unsafe { dav1d_get_picture(Some(ctx), Some(NonNull::from(&mut pic))) };
            if res.0 != 0 {
                // SAFETY: unref of an empty picture is a no-op.
                unsafe { dav1d_picture_unref(Some(NonNull::from(&mut pic))) };
                return last
                    .ok_or_else(|| CodecError::Corrupt(format!("AV1 data decoded to no picture (error {})", res.0)));
            }
            last = Some(OwnedPicture(pic));
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: closes the context opened in new().
        unsafe { dav1d_close(Some(NonNull::from(&mut self.ctx))) };
    }
}

struct OwnedPicture(Dav1dPicture);

impl Drop for OwnedPicture {
    fn drop(&mut self) {
        // SAFETY: the picture holds one reference, released once.
        unsafe { dav1d_picture_unref(Some(NonNull::from(&mut self.0))) };
    }
}

/// YCbCr → RGB coefficients (Kr, Kb) for an H.273 matrix code; `None` for identity (GBR).
fn coefficients(matrix: u32) -> Result<Option<(f32, f32)>, CodecError> {
    Ok(match matrix {
        m if m == DAV1D_MC_IDENTITY => None,
        m if m == DAV1D_MC_BT709 => Some((0.2126, 0.0722)),
        m if m == DAV1D_MC_FCC => Some((0.30, 0.11)),
        m if m == DAV1D_MC_BT470BG || m == DAV1D_MC_BT601 => Some((0.299, 0.114)),
        m if m == DAV1D_MC_SMPTE240 => Some((0.212, 0.087)),
        m if m == DAV1D_MC_BT2020_NCL || m == DAV1D_MC_BT2020_CL => Some((0.2627, 0.0593)),
        // Unspecified and reserved: BT.601, as libavif does.
        2 | 3 => Some((0.299, 0.114)),
        other => return Err(CodecError::Unsupported(format!("AVIF matrix coefficients {other} are not supported"))),
    })
}

fn convert(pic: &OwnedPicture, nclx: Option<(u16, bool)>, color: bool) -> Result<Plane16, CodecError> {
    let p = &pic.0;
    let (w, h) = (p.p.w as usize, p.p.h as usize);
    limits::check_dimensions(w as u32, h as u32)?;
    let depth = p.p.bpc as u32;
    if !matches!(depth, 8 | 10 | 12) {
        return Err(CodecError::Unsupported(format!("{depth}-bit AV1 is not supported")));
    }
    // SAFETY: seq_hdr is set on every output picture and lives as long as the picture.
    let seq = p.seq_hdr.map(|s| unsafe { s.as_ref() });
    let (matrix, full_range) = match nclx {
        Some((m, full)) => (u32::from(m), full),
        None => (seq.map_or(2, |s| s.mtrx), seq.is_some_and(|s| s.color_range != 0)),
    };
    let layout = p.p.layout;
    let gray = layout == DAV1D_PIXEL_LAYOUT_I400 || !color;
    let (ssx, ssy) = match layout {
        l if l == DAV1D_PIXEL_LAYOUT_I420 => (1usize, 1usize),
        l if l == DAV1D_PIXEL_LAYOUT_I422 => (1, 0),
        _ => (0, 0),
    };
    let bytes = if depth > 8 { 2 } else { 1 };
    let plane = |i: usize, pw: usize, ph: usize| -> Result<(*const u8, usize), CodecError> {
        let data = p.data[i].ok_or_else(|| CodecError::Corrupt("AV1 picture has no data".into()))?;
        let stride = p.stride[usize::from(i != 0)];
        if stride <= 0 || (stride as usize) < pw * bytes || ph == 0 {
            return Err(CodecError::Corrupt("AV1 picture has an invalid stride".into()));
        }
        Ok((data.as_ptr().cast::<u8>().cast_const(), stride as usize))
    };
    let read = |base: *const u8, stride: usize, x: usize, y: usize| -> f32 {
        // SAFETY: callers keep x < plane width and y < plane height, which the decoder backs
        // with at least stride*height bytes.
        unsafe {
            let at = base.add(y * stride + x * bytes);
            if bytes == 2 { f32::from(at.cast::<u16>().read_unaligned()) } else { f32::from(*at) }
        }
    };
    let max = ((1u32 << depth) - 1) as f32;
    let scale = (1u32 << (depth - 8)) as f32;
    let (y_off, y_rng, c_rng) = if full_range { (0.0, max, max) } else { (16.0 * scale, 219.0 * scale, 224.0 * scale) };
    let mid = (1u32 << (depth - 1)) as f32;
    let (ybase, ystride) = plane(0, w, h)?;
    let channels = if gray { 1 } else { 3 };
    let mut out = buffer::<u16>(w * h * channels)?;
    let to16 = |v: f32| (v.clamp(0.0, 1.0) * 65_535.0 + 0.5) as u16;
    if gray {
        for y in 0..h {
            for x in 0..w {
                out[y * w + x] = to16((read(ybase, ystride, x, y) - y_off) / y_rng);
            }
        }
        return Ok(Plane16 { width: w as u32, height: h as u32, channels, samples: out, bit_depth: depth as u8 });
    }
    let (cw, ch) = ((w + ssx) >> ssx, (h + ssy) >> ssy);
    let (ubase, cstride) = plane(1, cw, ch)?;
    let (vbase, _) = plane(2, cw, ch)?;
    let k = coefficients(matrix)?;
    // Chroma sample at luma position: centre-sited bilinear interpolation.
    let sample = |base: *const u8, x: usize, y: usize| -> f32 {
        if ssx == 0 && ssy == 0 {
            return read(base, cstride, x, y);
        }
        let fx = if ssx == 1 { ((x as f32) - 0.5) / 2.0 } else { x as f32 };
        let fy = if ssy == 1 { ((y as f32) - 0.5) / 2.0 } else { y as f32 };
        let (x0, y0) = (fx.floor().max(0.0) as usize, fy.floor().max(0.0) as usize);
        let (x1, y1) = ((x0 + 1).min(cw - 1), (y0 + 1).min(ch - 1));
        let (tx, ty) = ((fx - x0 as f32).clamp(0.0, 1.0), (fy - y0 as f32).clamp(0.0, 1.0));
        let a = read(base, cstride, x0.min(cw - 1), y0.min(ch - 1));
        let b = read(base, cstride, x1, y0.min(ch - 1));
        let c = read(base, cstride, x0.min(cw - 1), y1);
        let d = read(base, cstride, x1, y1);
        (a * (1.0 - tx) + b * tx) * (1.0 - ty) + (c * (1.0 - tx) + d * tx) * ty
    };
    for y in 0..h {
        for x in 0..w {
            let yy = read(ybase, ystride, x, y);
            let (u, v) = (sample(ubase, x, y), sample(vbase, x, y));
            let rgb = match k {
                None => [(v - y_off) / y_rng, (yy - y_off) / y_rng, (u - y_off) / y_rng],
                Some((kr, kb)) => {
                    let yn = (yy - y_off) / y_rng;
                    let (cb, cr) = ((u - mid) / c_rng, (v - mid) / c_rng);
                    let kg = 1.0 - kr - kb;
                    [
                        yn + 2.0 * (1.0 - kr) * cr,
                        yn - (2.0 * kb * (1.0 - kb) / kg) * cb - (2.0 * kr * (1.0 - kr) / kg) * cr,
                        yn + 2.0 * (1.0 - kb) * cb,
                    ]
                }
            };
            let o = (y * w + x) * 3;
            out[o] = to16(rgb[0]);
            out[o + 1] = to16(rgb[1]);
            out[o + 2] = to16(rgb[2]);
        }
    }
    Ok(Plane16 { width: w as u32, height: h as u32, channels, samples: out, bit_depth: depth as u8 })
}

/// Decodes a coded (`av01`) or derived (`grid`) item.
fn decode_item(heif: &Heif, id: u32, dec: &mut Decoder, color: bool) -> Result<Plane16, CodecError> {
    let item = heif.item(id).ok_or_else(|| CodecError::Corrupt("AVIF references a missing item".into()))?;
    let nclx = heif.nclx(id).map(|(_, _, m, full)| (m, full));
    match &item.kind {
        b"av01" => {
            let pic = dec.decode(&item.data)?;
            convert(&pic, nclx, color)
        }
        b"grid" => {
            let (g, tiles) = heif.grid_tiles(id, b"av01")?;
            // Tiles of one image share their colour description; the grid's own applies when
            // the first tile has none.
            let tile_nclx = tiles.first().and_then(|t| heif.nclx(t.id)).map(|(_, _, m, full)| (m, full)).or(nclx);
            let mut out: Option<Plane16> = None;
            let (mut tw, mut th) = (0u32, 0u32);
            for (i, tile) in tiles.iter().enumerate() {
                let t = convert(&dec.decode(&tile.data)?, tile_nclx, color)?;
                let o = match out.as_mut() {
                    Some(o) => o,
                    None => {
                        tw = t.width;
                        th = t.height;
                        container::heif::grid_fits(&g, tw, th)?;
                        let samples = buffer::<u16>(g.width as usize * g.height as usize * t.channels)?;
                        out.insert(Plane16 {
                            width: g.width,
                            height: g.height,
                            channels: t.channels,
                            samples,
                            bit_depth: t.bit_depth,
                        })
                    }
                };
                if t.width != tw || t.height != th || t.channels != o.channels {
                    return Err(CodecError::Corrupt("AVIF grid tiles differ in size".into()));
                }
                let (gx, gy) = ((i as u32 % g.columns) * tw, (i as u32 / g.columns) * th);
                let c = o.channels;
                let copy_w = tw.min(g.width - gx) as usize;
                for row in 0..th.min(g.height - gy) {
                    let src = &t.samples[(row * tw) as usize * c..][..copy_w * c];
                    let dst_at = ((gy + row) as usize * g.width as usize + gx as usize) * c;
                    o.samples[dst_at..dst_at + copy_w * c].copy_from_slice(src);
                }
            }
            out.ok_or_else(|| CodecError::Corrupt("AVIF grid has no tiles".into()))
        }
        other => {
            Err(CodecError::Unsupported(format!("AVIF item type {} is not supported", String::from_utf8_lossy(other))))
        }
    }
}

/// Decodes the primary image of an AVIF file.
pub(crate) fn decode(data: &[u8], threads: usize) -> Result<Picture, CodecError> {
    match catch_unwind(AssertUnwindSafe(|| decode_inner(data, threads))) {
        Ok(r) => r,
        Err(_) => Err(CodecError::Corrupt("AV1 decoder failed on malformed data".into())),
    }
}

/// Peak memory per pixel of decoding: the 16-bit RGB plane, alpha, RGBA16 and RGBA8.
const DECODE_BYTES_PER_PIXEL: u64 = 20;

/// Pixels of the largest AV1 frame that decoding `id` involves (the item, or one grid tile), as
/// declared by `ispe`.
fn frame_pixels(heif: &Heif, id: u32) -> Option<u64> {
    let item = heif.item(id)?;
    let tile = if &item.kind == b"grid" { *heif.references_from(id, b"dimg").first()? } else { id };
    heif.ispe(tile).map(|(w, h)| u64::from(w) * u64::from(h))
}

fn decode_inner(data: &[u8], threads: usize) -> Result<Picture, CodecError> {
    let heif = Heif::parse(data)?;
    let primary = heif.primary;
    if let Some((w, h)) = heif.ispe(primary) {
        limits::check_dimensions(w, h)?;
        limits::check_memory(w, h, DECODE_BYTES_PER_PIXEL)?;
    }
    // AV1 frames far larger than the file declares would be decoded before anything could
    // notice; some slack allows for encoders whose `ispe` is slightly off.
    let alpha_id = heif.alpha_of(primary);
    let declared = [Some(primary), alpha_id].into_iter().flatten().map(|id| frame_pixels(&heif, id));
    let max_frame = declared.collect::<Option<Vec<u64>>>().and_then(|v| v.into_iter().max());
    let mut dec = Decoder::new(threads, max_frame.map_or(limits::MAX_PIXELS, |p| p.saturating_mul(4)))?;
    let color = decode_item(&heif, primary, &mut dec, true)?;
    let alpha = match alpha_id {
        Some(a) => Some(decode_item(&heif, a, &mut dec, false)?),
        None => None,
    };
    let (w, h) = (color.width, color.height);
    if let Some(a) = &alpha
        && (a.width != w || a.height != h)
    {
        return Err(CodecError::Unsupported("AVIF alpha planes of a different size are not supported".into()));
    }
    let premultiplied = !heif.references_from(primary, b"prem").is_empty();
    let rgba_at = |i: usize| -> [u16; 4] {
        let a = alpha.as_ref().map_or(65_535, |a| a.samples[i]);
        let (r, g, b) = if color.channels == 1 {
            let v = color.samples[i];
            (v, v, v)
        } else {
            (color.samples[i * 3], color.samples[i * 3 + 1], color.samples[i * 3 + 2])
        };
        let unpremultiply = |v: u16| {
            if premultiplied && a > 0 {
                ((u32::from(v) * 65_535 + u32::from(a) / 2) / u32::from(a)).min(65_535) as u16
            } else {
                v
            }
        };
        [unpremultiply(r), unpremultiply(g), unpremultiply(b), a]
    };
    // Only the clean aperture is assembled; 16-bit samples are kept for deep images only.
    let (crop, orientation) = heif.transforms(primary, w, h)?;
    let [x0, y0, cw, ch] = crop.unwrap_or([0, 0, w, h]);
    if cw == 0 || ch == 0 {
        return Err(CodecError::Corrupt("AVIF clean aperture is empty".into()));
    }
    let high = color.bit_depth > 8;
    let out_px = cw as usize * ch as usize;
    let mut rgba8 = buffer::<u8>(out_px * 4)?;
    let mut rgba16 = if high { Some(buffer::<u16>(out_px * 4)?) } else { None };
    for row in 0..ch as usize {
        for col in 0..cw as usize {
            let px = rgba_at((y0 as usize + row) * w as usize + x0 as usize + col);
            let o = (row * cw as usize + col) * 4;
            for (d, &v) in rgba8[o..o + 4].iter_mut().zip(&px) {
                *d = crate::raster::to_8bit(v);
            }
            if let Some(r16) = rgba16.as_mut() {
                r16[o..o + 4].copy_from_slice(&px);
            }
        }
    }
    drop((color, alpha));
    let (w, h) = (cw, ch);
    let mut meta = Metadata::new();
    if let Some(icc) = heif.icc() {
        meta.set_icc(icc.to_vec());
    } else if let Some((primaries, transfer, _, _)) = heif.nclx(primary) {
        meta.icc = crate::meta::icc::from_cicp(primaries, transfer);
    }
    let (exif, xmp) = heif.metadata();
    if let Some(e) = exif {
        meta.set_exif(e);
    }
    meta.xmp = xmp.map(<[u8]>::to_vec);
    // irot/imir are authoritative in HEIF; EXIF orientation is informational only.
    meta.orientation = orientation;
    let mut pic = Picture::still(
        RgbaImage::from_raw(w, h, rgba8).ok_or_else(|| CodecError::Corrupt("AVIF size mismatch".into()))?,
        meta,
    );
    pic.rgba16 = rgba16;
    Ok(pic)
}

/// Encoder settings.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    pub quality: f32,
    /// rav1e speed 1 (slowest), 10.
    pub speed: u8,
    pub threads: usize,
}

/// Encodes RGBA as AVIF (10-bit 4:4:4, alpha with cleaned invisible pixels) and attaches
/// metadata.
pub(crate) fn encode(
    img: &RgbaImage,
    s: Settings,
    icc: Option<&[u8]>,
    exif: Option<&[u8]>,
    xmp: Option<&[u8]>,
) -> Result<Vec<u8>, CodecError> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    // SAFETY: RGBA8 is a repr(C) struct of four u8 (size 4, align 1), so a byte slice whose length
    // is a multiple of 4 reinterprets exactly as RGBA8 pixels.
    let pixels: &[ravif::RGBA8] = unsafe { std::slice::from_raw_parts(img.as_raw().as_ptr().cast(), w * h) };
    let quality = s.quality.clamp(1.0, 100.0);
    // Colour and alpha are encoded at the same time, each by its own rav1e pool.
    let threads = if crate::raster::has_alpha(img) { s.threads.div_ceil(2) } else { s.threads };
    let encoder = ravif::Encoder::new()
        .with_quality(quality)
        .with_alpha_quality(quality.clamp(50.0, 100.0))
        .with_speed(s.speed.clamp(1, 10))
        .with_bit_depth(ravif::BitDepth::Ten)
        .with_alpha_color_mode(ravif::AlphaColorMode::UnassociatedClean)
        .with_num_threads(Some(threads.max(1)));
    let encoded = catch_unwind(AssertUnwindSafe(|| encoder.encode_rgba(ravif::Img::new(pixels, w, h))))
        .map_err(|_| CodecError::Other("AV1 encoder failed".into()))?
        .map_err(|e| CodecError::Other(format!("AV1 encoder: {e}")))?;
    let mut out = encoded.avif_file;
    if icc.is_some() || exif.is_some() || xmp.is_some() {
        let mut heif = Heif::parse(&out)?;
        if let Some(icc) = icc {
            heif.set_icc(icc);
        }
        heif.add_metadata(exif, xmp);
        out = heif.write();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            let n = ((x * 7919 + y * 104_729) % 5) as u8;
            let edge = if (x / 12 + y / 9) % 3 == 0 { 60 } else { 0 };
            image::Rgba([(x * 180 / w) as u8 + n + edge, (y * 200 / h) as u8 + n, 90 + edge, 255])
        })
    }

    #[test]
    fn encode_then_decode_scores_well() {
        let img = photo(96, 64);
        let out = encode(&img, Settings { quality: 85.0, speed: 8, threads: 2 }, None, None, None).unwrap();
        let pic = decode(&out, 2).unwrap();
        assert_eq!(pic.first().dimensions(), (96, 64));
        let score = crate::quality::ssimulacra2(&img, pic.first());
        assert!(score > 70.0, "score {score}");
        assert!(pic.rgba16.is_some(), "10-bit output keeps high depth");
    }

    #[test]
    fn alpha_and_metadata_survive() {
        let img = RgbaImage::from_fn(48, 48, |x, y| {
            image::Rgba([200, (x * 5) as u8, (y * 5) as u8, if x < 24 { 255 } else { 60 }])
        });
        let exif = crate::meta::exif::minimal(6);
        let out =
            encode(&img, Settings { quality: 90.0, speed: 9, threads: 1 }, None, Some(&exif), Some(b"<x/>")).unwrap();
        let pic = decode(&out, 1).unwrap();
        let a = pic.first().get_pixel(40, 10).0[3];
        assert!((50..=70).contains(&a), "alpha {a}");
        assert_eq!(pic.meta.xmp.as_deref(), Some(&b"<x/>"[..]));
        // EXIF orientation is informational in HEIF.
        assert_eq!(pic.meta.orientation, 1);
    }

    #[test]
    fn garbage_is_corrupt() {
        let mut heif = crate::container::heif::build::single(
            b"avif",
            b"av01",
            vec![0x12, 0, 0x0A, 0x0B, 0, 0, 0, 0x24],
            vec![crate::container::heif::build::ispe(16, 16)],
        );
        heif.primary = 1;
        let err = decode(&heif.write(), 1).unwrap_err();
        assert!(matches!(err, CodecError::Corrupt(_)), "{err:?}");
    }
}
