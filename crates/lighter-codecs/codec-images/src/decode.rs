//! Pure-Rust decoding of every raster format except AV1 and HEVC, which need native decoders
//! and run in the sandboxed engine build.

use std::io::Cursor;

use image::RgbaImage;
use lighter_plugin_sdk::CodecError;

use crate::ImageFormat;
use crate::container;
use crate::limits;
use crate::meta::{Metadata, exif};
use crate::raster::{Frame, Picture};

/// What a caller needs from a decode.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DecodeOptions {
    /// Decode every animation frame (otherwise only the first).
    pub all_frames: bool,
    /// Keep samples above 8 bits in `Picture::rgba16`.
    pub keep_high_depth: bool,
}

impl DecodeOptions {
    pub(crate) const FULL: Self = Self { all_frames: true, keep_high_depth: true };
    pub(crate) const FIRST_FRAME: Self = Self { all_frames: false, keep_high_depth: false };
    /// First frame or page with its full sample depth (stills re-encoded losslessly).
    pub(crate) const STILL: Self = Self { all_frames: false, keep_high_depth: true };
}

/// Facts about the source coding that decide what an encoder may do.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SourceTraits {
    /// The source stores exact pixels (PNG, GIF, BMP, TIFF, lossless WebP/JXL).
    pub lossless: bool,
    /// The source is CMYK; conversions would need a colour engine.
    pub cmyk: bool,
    /// A GIF without a looping extension: it plays once.
    pub plays_once: bool,
}

/// A zero-filled buffer, failing cleanly instead of aborting when memory is short.
pub(crate) fn buffer<T: Default + Clone>(len: usize) -> Result<Vec<T>, CodecError> {
    let mut v = Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| CodecError::LimitExceeded(format!("not enough memory for a {len}-sample image buffer")))?;
    v.resize(len, T::default());
    Ok(v)
}

fn rgba_image(w: u32, h: u32, data: Vec<u8>) -> Result<RgbaImage, CodecError> {
    RgbaImage::from_raw(w, h, data).ok_or_else(|| CodecError::Corrupt("decoded image has an unexpected size".into()))
}

/// Decodes `data` as `format` with the pure-Rust decoders.
pub(crate) fn decode(
    format: ImageFormat,
    data: &[u8],
    opts: DecodeOptions,
) -> Result<(Picture, SourceTraits), CodecError> {
    match format {
        ImageFormat::Png => {
            decode_png(data, opts).map(|d| (d.picture, SourceTraits { lossless: true, ..SourceTraits::default() }))
        }
        ImageFormat::Jpeg => decode_jpeg(data),
        ImageFormat::WebP => decode_webp(data, opts),
        ImageFormat::Gif => decode_gif(data, opts),
        ImageFormat::Tiff => decode_tiff(data, opts),
        ImageFormat::Jxl => decode_jxl(data, opts),
        ImageFormat::Bmp => decode_bmp(data),
        ImageFormat::Avif | ImageFormat::Heic => {
            Err(CodecError::Unsupported(format!("{} needs the sandboxed native decoder", format.name())))
        }
    }
}

/// PNG decoded at its own sample layout (for lossless re-encoding) and as RGBA.
pub(crate) struct PngDecoded {
    pub picture: Picture,
    /// Samples exactly as stored (rows packed, no filter bytes) for the first image.
    pub raw: Vec<u8>,
    pub color_type: png::ColorType,
    pub bit_depth: png::BitDepth,
    pub palette: Option<Vec<u8>>,
    pub trns: Option<Vec<u8>>,
    pub animated: bool,
}

fn png_error(e: png::DecodingError) -> CodecError {
    match e {
        png::DecodingError::IoError(e) => CodecError::from(e),
        png::DecodingError::LimitsExceeded => CodecError::LimitExceeded("PNG exceeds the decoding memory limit".into()),
        other => CodecError::Corrupt(format!("PNG: {other}")),
    }
}

pub(crate) fn decode_png(data: &[u8], opts: DecodeOptions) -> Result<PngDecoded, CodecError> {
    let limit = png::Limits { bytes: limits::MAX_DECODE_BYTES };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(data), limit);
    decoder.set_transformations(png::Transformations::IDENTITY);
    let mut reader = decoder.read_info().map_err(png_error)?;
    let info = reader.info();
    let (w, h) = (info.width, info.height);
    limits::check_dimensions(w, h)?;
    let color_type = info.color_type;
    let bit_depth = info.bit_depth;
    let palette = info.palette.as_ref().map(|p| p.to_vec());
    let trns = info.trns.as_ref().map(|t| t.to_vec());
    let animation = info.animation_control;
    let mut meta = Metadata::new();
    if let Some(icc) = &info.icc_profile {
        meta.set_icc(icc.to_vec());
    }
    if let Some(e) = &info.exif_metadata {
        meta.set_exif(e);
    }
    for t in &info.utf8_text {
        if t.keyword == "XML:com.adobe.xmp"
            && let Ok(text) = t.get_text()
        {
            meta.xmp = Some(text.into_bytes());
        }
    }
    let size = reader.output_buffer_size().ok_or_else(|| CodecError::LimitExceeded("PNG frame is too large".into()))?;
    // Raw rows, RGBA8 and (16-bit images) RGBA16 are held at once.
    let keep16 = opts.keep_high_depth && bit_depth == png::BitDepth::Sixteen;
    let raw_per_pixel = (size as u64).div_ceil(u64::from(w) * u64::from(h));
    limits::check_memory(w, h, raw_per_pixel + 4 + if keep16 { 8 } else { 0 })?;
    let mut raw = buffer::<u8>(size)?;
    let first = reader.next_frame(&mut raw).map_err(png_error)?;
    raw.truncate(first.buffer_size());
    let first_is_frame = reader.info().frame_control.is_some();
    let layout = PngLayout { color_type, bit_depth, palette: palette.as_deref(), trns: trns.as_deref() };
    let (rgba, rgba16) = layout.expand(&raw, w, h, keep16)?;
    let mut picture = Picture::still(rgba_image(w, h, rgba)?, meta);
    picture.rgba16 = rgba16;
    let animated = animation.is_some_and(|a| a.num_frames > 1);
    if animated && opts.all_frames {
        let ac = animation.expect("checked");
        picture.loop_count = ac.num_plays;
        picture.rgba16 = None;
        let mut frames: Vec<Frame> = Vec::new();
        let mut canvas = buffer::<u8>(w as usize * h as usize * 4)?;
        let mut sub = buffer::<u8>(size)?;
        let mut pending_first = first_is_frame.then(|| raw.clone());
        for index in 0..ac.num_frames {
            limits::check_animation(w, h, index as usize + 1)?;
            let frame_data = match pending_first.take() {
                Some(d) => d,
                None => {
                    let out = match reader.next_frame(&mut sub) {
                        Ok(out) => out,
                        Err(png::DecodingError::Parameter(_)) => break,
                        Err(e) => return Err(png_error(e)),
                    };
                    sub[..out.buffer_size()].to_vec()
                }
            };
            let Some(fc) = reader.info().frame_control else { break };
            let (fw, fh) = (fc.width, fc.height);
            if fc.x_offset.checked_add(fw).is_none_or(|r| r > w) || fc.y_offset.checked_add(fh).is_none_or(|b| b > h) {
                return Err(CodecError::Corrupt("APNG frame lies outside the canvas".into()));
            }
            let (sub_rgba, _) = layout.expand(&frame_data, fw, fh, false)?;
            let saved = (fc.dispose_op == png::DisposeOp::Previous).then(|| canvas.clone());
            blit(&mut canvas, w, &sub_rgba, fw, fh, fc.x_offset, fc.y_offset, fc.blend_op == png::BlendOp::Over);
            let den = if fc.delay_den == 0 { 100 } else { u32::from(fc.delay_den) };
            let delay_ms = u32::from(fc.delay_num) * 1000 / den;
            frames.push(Frame { rgba: rgba_image(w, h, canvas.clone())?, delay_ms });
            match fc.dispose_op {
                png::DisposeOp::Background => clear_rect(&mut canvas, w, fc.x_offset, fc.y_offset, fw, fh),
                png::DisposeOp::Previous => {
                    if let Some(s) = saved {
                        canvas = s;
                    } else {
                        clear_rect(&mut canvas, w, fc.x_offset, fc.y_offset, fw, fh);
                    }
                }
                png::DisposeOp::None => {}
            }
        }
        if !frames.is_empty() {
            picture.frames = frames;
        }
    }
    Ok(PngDecoded { picture, raw, color_type, bit_depth, palette, trns, animated })
}

#[allow(clippy::too_many_arguments)]
fn blit(canvas: &mut [u8], cw: u32, src: &[u8], w: u32, h: u32, x0: u32, y0: u32, over: bool) {
    for y in 0..h as usize {
        let dst_row = ((y0 as usize + y) * cw as usize + x0 as usize) * 4;
        let src_row = y * w as usize * 4;
        let dst = &mut canvas[dst_row..dst_row + w as usize * 4];
        let s = &src[src_row..src_row + w as usize * 4];
        if !over {
            dst.copy_from_slice(s);
            continue;
        }
        for (d, s) in dst.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
            let sa = u32::from(s[3]);
            if sa == 255 {
                d.copy_from_slice(s);
            } else if sa > 0 {
                let da = u32::from(d[3]);
                let out_a = sa * 255 + da * (255 - sa);
                for c in 0..3 {
                    let v = (u32::from(s[c]) * sa * 255 + u32::from(d[c]) * da * (255 - sa) + out_a / 2) / out_a;
                    d[c] = v.min(255) as u8;
                }
                d[3] = ((out_a + 127) / 255) as u8;
            }
        }
    }
}

fn clear_rect(canvas: &mut [u8], cw: u32, x0: u32, y0: u32, w: u32, h: u32) {
    for y in y0..y0 + h {
        let at = (y as usize * cw as usize + x0 as usize) * 4;
        canvas[at..at + w as usize * 4].fill(0);
    }
}

/// Sample layout of a PNG image for expansion to RGBA.
pub(crate) struct PngLayout<'a> {
    pub color_type: png::ColorType,
    pub bit_depth: png::BitDepth,
    pub palette: Option<&'a [u8]>,
    pub trns: Option<&'a [u8]>,
}

impl PngLayout<'_> {
    /// RGBA8, and RGBA16 when the source has 16-bit samples.
    /// RGBA8 of the raw samples, plus RGBA16 for 16-bit images when `keep16` is set.
    pub(crate) fn expand(
        &self,
        raw: &[u8],
        w: u32,
        h: u32,
        keep16: bool,
    ) -> Result<(Vec<u8>, Option<Vec<u16>>), CodecError> {
        use png::ColorType as C;
        let bits = self.bit_depth as usize;
        let channels = match self.color_type {
            C::Grayscale | C::Indexed => 1,
            C::GrayscaleAlpha => 2,
            C::Rgb => 3,
            C::Rgba => 4,
        };
        let row_bytes = (w as usize * channels * bits).div_ceil(8);
        if raw.len() < row_bytes * h as usize {
            return Err(CodecError::Corrupt("PNG image data is shorter than its header declares".into()));
        }
        let pixels = w as usize * h as usize;
        let mut out = buffer::<u8>(pixels * 4)?;
        let mut out16 = if bits == 16 && keep16 { Some(buffer::<u16>(pixels * 4)?) } else { None };
        let max = (1u32 << bits.min(16)) - 1;
        let trns16 =
            |i: usize| self.trns.and_then(|t| t.get(i * 2..i * 2 + 2)).map(|b| u16::from_be_bytes([b[0], b[1]]));
        for y in 0..h as usize {
            let row = &raw[y * row_bytes..(y + 1) * row_bytes];
            let sample = |i: usize| -> u32 {
                match bits {
                    16 => u32::from(u16::from_be_bytes([row[2 * i], row[2 * i + 1]])),
                    8 => u32::from(row[i]),
                    _ => {
                        let bit = i * bits;
                        u32::from((row[bit / 8] >> (8 - bits - bit % 8)) & ((1u8 << bits) - 1))
                    }
                }
            };
            for x in 0..w as usize {
                let o = (y * w as usize + x) * 4;
                let px16: [u32; 4] = match self.color_type {
                    C::Grayscale => {
                        let v = sample(x);
                        let a = if trns16(0).is_some_and(|t| u32::from(t) == v) { 0 } else { max };
                        [v, v, v, a]
                    }
                    C::Rgb => {
                        let (r, g, b) = (sample(x * 3), sample(x * 3 + 1), sample(x * 3 + 2));
                        let key = (trns16(0), trns16(1), trns16(2));
                        let transparent = matches!(key, (Some(kr), Some(kg), Some(kb)) if u32::from(kr) == r && u32::from(kg) == g && u32::from(kb) == b);
                        [r, g, b, if transparent { 0 } else { max }]
                    }
                    C::Indexed => {
                        let i = sample(x) as usize;
                        let pal =
                            self.palette.ok_or_else(|| CodecError::Corrupt("indexed PNG without a palette".into()))?;
                        let rgb = pal.get(i * 3..i * 3 + 3).unwrap_or(&[0, 0, 0]);
                        let a = self.trns.and_then(|t| t.get(i)).copied().unwrap_or(255);
                        out[o..o + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], a]);
                        continue;
                    }
                    C::GrayscaleAlpha => {
                        let (v, a) = (sample(x * 2), sample(x * 2 + 1));
                        [v, v, v, a]
                    }
                    C::Rgba => [sample(x * 4), sample(x * 4 + 1), sample(x * 4 + 2), sample(x * 4 + 3)],
                };
                match bits {
                    16 => {
                        let o16 = out16.as_mut().expect("16-bit buffer");
                        for c in 0..4 {
                            o16[o + c] = px16[c] as u16;
                            out[o + c] = ((px16[c] * 255 + 32_767) / 65_535) as u8;
                        }
                    }
                    8 => {
                        for c in 0..4 {
                            out[o + c] = px16[c] as u8;
                        }
                    }
                    _ => {
                        for c in 0..4 {
                            out[o + c] = (px16[c] * 255 / max) as u8;
                        }
                    }
                }
            }
        }
        Ok((out, out16))
    }
}

fn decode_jpeg(data: &[u8]) -> Result<(Picture, SourceTraits), CodecError> {
    let info = container::jpeg::parse(data)?;
    limits::check_dimensions(info.width, info.height)?;
    let meta = info.metadata();
    let cmyk = info.is_cmyk();
    let rgba = decode_jpeg_pixels(data, info.width, info.height)?;
    Ok((Picture::still(rgba, meta), SourceTraits { lossless: false, cmyk, plays_once: false }))
}

/// Decodes JPEG pixels to RGBA with zune-jpeg.
pub(crate) fn decode_jpeg_pixels(data: &[u8], w: u32, h: u32) -> Result<RgbaImage, CodecError> {
    use zune_core::bytestream::ZCursor;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(limits::MAX_SIDE as usize)
        .set_max_height(limits::MAX_SIDE as usize);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), options);
    let pixels = decoder.decode().map_err(|e| CodecError::Corrupt(format!("JPEG: {e:?}")))?;
    let (dw, dh) = decoder.info().map(|i| (u32::from(i.width), u32::from(i.height))).unwrap_or((w, h));
    rgba_image(dw, dh, pixels)
}

fn webp_error(e: image_webp::DecodingError) -> CodecError {
    match e {
        image_webp::DecodingError::IoError(e) => CodecError::from(e),
        image_webp::DecodingError::MemoryLimitExceeded => {
            CodecError::LimitExceeded("WebP exceeds the decoding memory limit".into())
        }
        other => CodecError::Corrupt(format!("WebP: {other}")),
    }
}

fn decode_webp(data: &[u8], opts: DecodeOptions) -> Result<(Picture, SourceTraits), CodecError> {
    let chunks = container::riff::chunks(data)?;
    let lossless = container::riff::is_lossless(&chunks);
    let (icc, exif_raw, xmp) = container::riff::metadata(&chunks);
    let mut meta = Metadata::new();
    if let Some(icc) = icc {
        meta.set_icc(icc.to_vec());
    }
    if let Some(e) = exif_raw {
        meta.set_exif(e);
    }
    meta.xmp = xmp.map(<[u8]>::to_vec);
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(data)).map_err(webp_error)?;
    decoder.set_memory_limit(limits::MAX_DECODE_BYTES);
    let (w, h) = decoder.dimensions();
    limits::check_dimensions(w, h)?;
    let channels = if decoder.has_alpha() { 4 } else { 3 };
    let size = w as usize * h as usize * channels;
    let mut buf = buffer::<u8>(size)?;
    let to_rgba = |buf: &[u8]| -> Result<RgbaImage, CodecError> {
        if channels == 4 {
            return rgba_image(w, h, buf.to_vec());
        }
        let mut out = buffer::<u8>(w as usize * h as usize * 4)?;
        for (o, i) in out.chunks_exact_mut(4).zip(buf.chunks_exact(3)) {
            o.copy_from_slice(&[i[0], i[1], i[2], 255]);
        }
        rgba_image(w, h, out)
    };
    if decoder.is_animated() {
        let loop_count = match decoder.loop_count() {
            image_webp::LoopCount::Forever => 0,
            image_webp::LoopCount::Times(n) => u32::from(n.get()),
        };
        let mut frames = Vec::new();
        loop {
            let index = frames.len();
            if !opts.all_frames && index == 1 {
                break;
            }
            limits::check_animation(w, h, index + 1)?;
            match decoder.read_frame(&mut buf) {
                Ok(delay) => frames.push(Frame { rgba: to_rgba(&buf)?, delay_ms: delay }),
                Err(image_webp::DecodingError::NoMoreFrames) => break,
                Err(e) => return Err(webp_error(e)),
            }
        }
        if frames.is_empty() {
            return Err(CodecError::Corrupt("animated WebP has no frames".into()));
        }
        let pic = Picture { frames, loop_count, rgba16: None, meta };
        return Ok((pic, SourceTraits { lossless, ..SourceTraits::default() }));
    }
    decoder.read_image(&mut buf).map_err(webp_error)?;
    Ok((Picture::still(to_rgba(&buf)?, meta), SourceTraits { lossless, ..SourceTraits::default() }))
}

fn decode_gif(data: &[u8], opts: DecodeOptions) -> Result<(Picture, SourceTraits), CodecError> {
    let mut raw: Vec<(Vec<u8>, u32)> = Vec::new();
    let info = container::gif::decode(data, |index, canvas| {
        if opts.all_frames || index == 0 {
            let bytes = (raw.len() as u64 + 1) * canvas.rgba.len() as u64;
            if bytes > limits::MAX_ANIMATION_BYTES {
                return Err(CodecError::LimitExceeded(format!(
                    "animation needs more than {} MB of decoded frames",
                    limits::MAX_ANIMATION_BYTES >> 20
                )));
            }
            raw.push((canvas.rgba.to_vec(), u32::from(canvas.delay_cs) * 10));
        }
        Ok(())
    })?;
    let frames = raw
        .into_iter()
        .map(|(px, delay_ms)| Ok(Frame { rgba: rgba_image(info.width, info.height, px)?, delay_ms }))
        .collect::<Result<Vec<_>, CodecError>>()?;
    let mut meta = Metadata::new();
    if let Some(icc) = info.icc {
        meta.set_icc(icc);
    }
    meta.xmp = info.xmp;
    let loop_count = match info.repeat {
        Some(gif::Repeat::Infinite) => 0,
        None => 1,
        // NETSCAPE specifies repetitions after the first play. Other formats use total plays.
        Some(gif::Repeat::Finite(n)) => u32::from(n) + 1,
    };
    let traits = SourceTraits { lossless: true, cmyk: false, plays_once: info.repeat.is_none() };
    Ok((Picture { frames, loop_count, rgba16: None, meta }, traits))
}

fn tiff_error(e: tiff::TiffError) -> CodecError {
    match e {
        tiff::TiffError::IoError(e) => CodecError::from(e),
        tiff::TiffError::LimitsExceeded => CodecError::LimitExceeded("TIFF exceeds the decoding memory limit".into()),
        tiff::TiffError::UnsupportedError(u) => CodecError::Unsupported(format!("TIFF: {u}")),
        other => CodecError::Corrupt(format!("TIFF: {other}")),
    }
}

/// Opens a TIFF decoder with Lighter's limits.
pub(crate) fn tiff_decoder(data: &[u8]) -> Result<tiff::decoder::Decoder<Cursor<&[u8]>>, CodecError> {
    let mut l = tiff::decoder::Limits::default();
    l.decoding_buffer_size = limits::MAX_DECODE_BYTES;
    l.intermediate_buffer_size = limits::MAX_DECODE_BYTES;
    l.ifd_value_size = 64 << 20;
    Ok(tiff::decoder::Decoder::new(Cursor::new(data)).map_err(tiff_error)?.with_limits(l))
}

/// Decoded samples of the current TIFF page as bytes (native byte order).
pub(crate) fn tiff_samples(result: tiff::decoder::DecodingResult) -> Vec<u8> {
    use tiff::decoder::DecodingResult as R;
    match result {
        R::U8(v) => v,
        R::I8(v) => v.into_iter().map(|x| x as u8).collect(),
        R::U16(v) => v.into_iter().flat_map(u16::to_ne_bytes).collect(),
        R::I16(v) => v.into_iter().flat_map(i16::to_ne_bytes).collect(),
        R::F16(v) => v.into_iter().flat_map(|x| x.to_bits().to_ne_bytes()).collect(),
        R::U32(v) => v.into_iter().flat_map(u32::to_ne_bytes).collect(),
        R::I32(v) => v.into_iter().flat_map(i32::to_ne_bytes).collect(),
        R::F32(v) => v.into_iter().flat_map(f32::to_ne_bytes).collect(),
        R::U64(v) => v.into_iter().flat_map(u64::to_ne_bytes).collect(),
        R::I64(v) => v.into_iter().flat_map(i64::to_ne_bytes).collect(),
        R::F64(v) => v.into_iter().flat_map(f64::to_ne_bytes).collect(),
    }
}

fn decode_tiff(data: &[u8], opts: DecodeOptions) -> Result<(Picture, SourceTraits), CodecError> {
    let structure = container::tiff::Tiff::parse(data)?;
    let big = structure.big_endian;
    let page = &structure.pages[0];
    let mut meta = Metadata::new();
    if let Some(icc) = page.ifd.get(container::tiff::TAG_ICC) {
        meta.set_icc(icc.value.clone());
    }
    meta.xmp = page.ifd.get(container::tiff::TAG_XMP).map(|e| e.value.clone());
    meta.iptc = page.ifd.get(container::tiff::TAG_IPTC).map(|e| e.value.clone());
    let orientation =
        page.ifd.uint(container::tiff::TAG_ORIENTATION, big).filter(|o| (1..=8).contains(o)).unwrap_or(1) as u8;
    if let Some(e) = container::tiff::exif_block(page, big, u16::from(orientation)) {
        meta.exif = Some(e);
    }
    meta.orientation = orientation;
    let photometric = page.ifd.uint(container::tiff::TAG_PHOTOMETRIC, big).unwrap_or(1);
    let color_map = page.ifd.get(container::tiff::TAG_COLOR_MAP).map(|e| e.uints(big));

    let mut decoder = tiff_decoder(data)?;
    let (w, h) = decoder.dimensions().map_err(tiff_error)?;
    limits::check_dimensions(w, h)?;
    let color = decoder.colortype().map_err(tiff_error)?;
    let samples = tiff_pixels(decoder.read_image().map_err(tiff_error)?)?;
    let (rgba, rgba16) = tiff_to_rgba(&samples, w, h, color, photometric, color_map.as_deref(), opts.keep_high_depth)?;
    let mut pic = Picture::still(rgba_image(w, h, rgba)?, meta);
    pic.rgba16 = rgba16;
    let cmyk = matches!(color, tiff::ColorType::CMYK(_) | tiff::ColorType::CMYKA(_));
    Ok((pic, SourceTraits { lossless: true, cmyk, plays_once: false }))
}

/// Decoded TIFF samples, ready for conversion to RGBA.
enum TiffSamples {
    /// Unsigned samples of 8 bits or fewer, packed, rows padded to whole bytes.
    Packed(Vec<u8>),
    /// Wider samples scaled to 16 bits: 16-bit as is, 32/64-bit integers by their top bits,
    /// floating point clamped to 0-1 (values as stored; the profile still describes them).
    Wide(Vec<u16>),
}

fn tiff_pixels(result: tiff::decoder::DecodingResult) -> Result<TiffSamples, CodecError> {
    use tiff::decoder::DecodingResult as R;
    fn unit(x: f32) -> u16 {
        if x.is_nan() { 0 } else { (x.clamp(0.0, 1.0) * 65_535.0 + 0.5) as u16 }
    }
    Ok(match result {
        R::U8(v) => TiffSamples::Packed(v),
        R::U16(v) => TiffSamples::Wide(v),
        R::U32(v) => {
            TiffSamples::Wide(v.into_iter().map(|x| ((u64::from(x) * 65_535 + (1 << 31)) >> 32) as u16).collect())
        }
        R::U64(v) => TiffSamples::Wide(v.into_iter().map(|x| (x >> 48) as u16).collect()),
        R::F16(v) => TiffSamples::Wide(v.into_iter().map(|x| unit(x.to_f32())).collect()),
        R::F32(v) => TiffSamples::Wide(v.into_iter().map(unit).collect()),
        R::F64(v) => TiffSamples::Wide(v.into_iter().map(|x| unit(x as f32)).collect()),
        R::I8(_) | R::I16(_) | R::I32(_) | R::I64(_) => {
            return Err(CodecError::Unsupported("TIFF images with signed integer samples cannot be converted".into()));
        }
    })
}

/// Converts decoded TIFF samples to RGBA8, plus RGBA16 when `keep16` is set and the samples
/// are wider than 8 bits (gray and RGB, with or without alpha).
fn tiff_to_rgba(
    samples: &TiffSamples,
    w: u32,
    h: u32,
    color: tiff::ColorType,
    photometric: u64,
    color_map: Option<&[u64]>,
    keep16: bool,
) -> Result<(Vec<u8>, Option<Vec<u16>>), CodecError> {
    use tiff::ColorType as C;
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Gray,
        Rgb,
        Cmyk,
        Palette,
    }
    let pixels = w as usize * h as usize;
    let (kind, channels, bits) = match color {
        C::Gray(b) => (Kind::Gray, 1, b),
        C::GrayA(b) => (Kind::Gray, 2, b),
        C::RGB(b) => (Kind::Rgb, 3, b),
        C::RGBA(b) => (Kind::Rgb, 4, b),
        C::CMYK(b) => (Kind::Cmyk, 4, b),
        C::CMYKA(b) => (Kind::Cmyk, 5, b),
        C::Palette(b) => (Kind::Palette, 1, b),
        other => return Err(CodecError::Unsupported(format!("TIFF colour type {other:?} cannot be converted"))),
    };
    let (row_len, max) = match samples {
        TiffSamples::Packed(_) if bits == 0 || bits > 8 => {
            return Err(CodecError::Corrupt(format!("TIFF declares {bits}-bit samples but holds bytes")));
        }
        TiffSamples::Packed(_) => ((w as usize * channels * usize::from(bits)).div_ceil(8), (1u32 << bits) - 1),
        TiffSamples::Wide(_) => (w as usize * channels, 65_535),
    };
    let available = match samples {
        TiffSamples::Packed(v) => v.len(),
        TiffSamples::Wide(v) => v.len(),
    };
    if available < row_len * h as usize {
        return Err(CodecError::Corrupt("TIFF image data is shorter than its header declares".into()));
    }
    let wide = keep16 && matches!(samples, TiffSamples::Wide(_)) && matches!(kind, Kind::Gray | Kind::Rgb);
    let mut out = buffer::<u8>(pixels * 4)?;
    let mut out16 = if wide { Some(buffer::<u16>(pixels * 4)?) } else { None };
    let invert = photometric == 0;
    for y in 0..h as usize {
        for x in 0..w as usize {
            // Sample `c` of this pixel, 0..=max.
            let get = |c: usize| -> u32 {
                let s = x * channels + c;
                match samples {
                    TiffSamples::Wide(v) => u32::from(v[y * row_len + s]),
                    TiffSamples::Packed(v) if bits == 8 => u32::from(v[y * row_len + s]),
                    TiffSamples::Packed(v) => {
                        let bit = s * usize::from(bits);
                        let byte = v[y * row_len + bit / 8];
                        u32::from((byte >> (8 - usize::from(bits) - bit % 8)) & ((1u16 << bits) - 1) as u8)
                    }
                }
            };
            let to16 = |v: u32| ((v * 65_535 + max / 2) / max) as u16;
            let gray = |v: u32| to16(if invert { max - v } else { v });
            let px: [u16; 4] = match kind {
                Kind::Gray => {
                    let v = gray(get(0));
                    [v, v, v, if channels == 2 { to16(get(1)) } else { 65_535 }]
                }
                Kind::Rgb => {
                    [to16(get(0)), to16(get(1)), to16(get(2)), if channels == 4 { to16(get(3)) } else { 65_535 }]
                }
                Kind::Cmyk => {
                    let k = 65_535 - u32::from(to16(get(3)));
                    let ch = |c: usize| ((65_535 - u32::from(to16(get(c)))) * k / 65_535) as u16;
                    [ch(0), ch(1), ch(2), if channels == 5 { to16(get(4)) } else { 65_535 }]
                }
                Kind::Palette => {
                    let map =
                        color_map.ok_or_else(|| CodecError::Corrupt("palette TIFF without a colour map".into()))?;
                    let n = map.len() / 3;
                    let idx = get(0) as usize;
                    let c = |k: usize| map.get(k * n + idx).map_or(0, |&v| v.min(65_535) as u16);
                    [c(0), c(1), c(2), 65_535]
                }
            };
            let i = (y * w as usize + x) * 4;
            for (o, &v) in out[i..i + 4].iter_mut().zip(&px) {
                *o = crate::raster::to_8bit(v);
            }
            if let Some(o16) = out16.as_mut() {
                o16[i..i + 4].copy_from_slice(&px);
            }
        }
    }
    Ok((out, out16))
}

fn decode_jxl(data: &[u8], opts: DecodeOptions) -> Result<(Picture, SourceTraits), CodecError> {
    use jxl_oxide::{AllocTracker, EnumColourEncoding, JxlImage, RenderingIntent};
    let mut image = JxlImage::builder()
        .alloc_tracker(AllocTracker::with_limit(limits::MAX_DECODE_BYTES))
        .read(Cursor::new(data))
        .map_err(|e| CodecError::Corrupt(format!("JPEG XL: {e}")))?;
    let (w, h) = (image.width(), image.height());
    limits::check_dimensions(w, h)?;
    let header = image.image_header();
    let xyb = header.metadata.xyb_encoded;
    let high_depth = header.metadata.bit_depth.bits_per_sample() > 8;
    let icc_encoded = matches!(header.metadata.colour_encoding, jxl_oxide::color::ColourEncoding::IccProfile(_));
    // Gray with the sRGB curve reads the same as sRGB without a profile.
    let plain_srgb = {
        use jxl_oxide::color::{ColourEncoding, ColourSpace, TransferFunction, WhitePoint};
        let e = &header.metadata.colour_encoding;
        e.is_srgb()
            || matches!(
                e,
                ColourEncoding::Enum(EnumColourEncoding {
                    colour_space: ColourSpace::Grey,
                    white_point: WhitePoint::D65,
                    tf: TransferFunction::Srgb,
                    ..
                })
            )
    };
    let tps = header.metadata.animation.as_ref().map(|a| (a.tps_numerator, a.tps_denominator));
    let loop_count = header.metadata.animation.as_ref().map_or(0, |a| a.num_loops);
    let mut meta = Metadata::new();
    if xyb && icc_encoded {
        // Without a colour engine the XYB samples can only be rendered to an enumerated space.
        image.request_color_encoding(EnumColourEncoding::srgb(RenderingIntent::Relative));
    } else if let Some(icc) = image.original_icc() {
        meta.set_icc(icc.to_vec());
    } else if !plain_srgb {
        // An enumerated space other than sRGB (Display P3, Rec. 2020, linear, …): pixels are
        // rendered in it, so they need a profile that says so.
        meta.set_icc(image.rendered_icc());
    }
    let (exif_box, xmp) = container::jxl::metadata(data)?;
    if let Some(e) = exif_box {
        meta.set_exif(&e);
    }
    meta.xmp = xmp;
    // Rendering applies the codestream orientation.
    meta.orientation = 1;
    let keyframes = image.num_loaded_keyframes();
    if keyframes == 0 {
        return Err(CodecError::Corrupt("JPEG XL has no frames".into()));
    }
    let count = if opts.all_frames { keyframes } else { 1 };
    let mut frames = Vec::with_capacity(count);
    let mut rgba16 = None;
    for k in 0..count {
        limits::check_animation(w, h, k + 1)?;
        let render = image.render_frame(k).map_err(|e| CodecError::Corrupt(format!("JPEG XL: {e}")))?;
        let delay_ms = tps.map_or(0, |(n, d)| {
            if n == 0 { 0 } else { (u64::from(render.duration()) * 1000 * u64::from(d) / u64::from(n)) as u32 }
        });
        let mut stream = render.stream();
        let (sw, sh, ch) = (stream.width(), stream.height(), stream.channels() as usize);
        let px = sw as usize * sh as usize;
        let mut samples = buffer::<u16>(px * ch)?;
        stream.write_to_buffer(&mut samples);
        let mut out8 = buffer::<u8>(px * 4)?;
        let mut out16 = (high_depth && k == 0 && opts.keep_high_depth).then(|| Vec::with_capacity(px * 4));
        for (i, s) in samples.chunks_exact(ch).enumerate() {
            let px16 = match ch {
                1 => [s[0], s[0], s[0], 65_535],
                2 => [s[0], s[0], s[0], s[1]],
                3 => [s[0], s[1], s[2], 65_535],
                _ => [s[0], s[1], s[2], s[3]],
            };
            for c in 0..4 {
                out8[i * 4 + c] = ((u32::from(px16[c]) * 255 + 32_767) / 65_535) as u8;
            }
            if let Some(o) = out16.as_mut() {
                o.extend_from_slice(&px16);
            }
        }
        if k == 0 {
            rgba16 = out16;
        }
        frames.push(Frame { rgba: rgba_image(sw, sh, out8)?, delay_ms });
    }
    let lossless = !xyb;
    Ok((Picture { frames, loop_count, rgba16, meta }, SourceTraits { lossless, ..SourceTraits::default() }))
}

fn decode_bmp(data: &[u8]) -> Result<(Picture, SourceTraits), CodecError> {
    use image::ImageDecoder;
    let mut decoder =
        image::codecs::bmp::BmpDecoder::new(Cursor::new(data)).map_err(|e| CodecError::Corrupt(format!("BMP: {e}")))?;
    let mut l = image::Limits::default();
    l.max_alloc = Some(limits::MAX_DECODE_BYTES as u64);
    decoder.set_limits(l).map_err(|e| CodecError::LimitExceeded(format!("BMP: {e}")))?;
    let (w, h) = decoder.dimensions();
    limits::check_dimensions(w, h)?;
    let img = image::DynamicImage::from_decoder(decoder).map_err(|e| CodecError::Corrupt(format!("BMP: {e}")))?;
    Ok((Picture::still(img.to_rgba8(), Metadata::new()), SourceTraits { lossless: true, ..SourceTraits::default() }))
}

/// EXIF orientation of the decoded picture, used by previews and display.
pub(crate) fn display_orientation(pic: &Picture) -> u8 {
    if (1..=8).contains(&pic.meta.orientation) {
        pic.meta.orientation
    } else {
        pic.meta.exif.as_deref().and_then(exif::orientation).unwrap_or(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(
        color: png::ColorType,
        depth: png::BitDepth,
        w: u32,
        h: u32,
        data: &[u8],
        trns: Option<&[u8]>,
        plte: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(color);
            enc.set_depth(depth);
            if let Some(t) = trns {
                enc.set_trns(t.to_vec());
            }
            if let Some(p) = plte {
                enc.set_palette(p.to_vec());
            }
            let mut wr = enc.write_header().unwrap();
            wr.write_image_data(data).unwrap();
        }
        out
    }

    #[test]
    fn png_expansion_covers_layouts() {
        // 2-bit gray: values 0..3 → 0, 85, 170, 255.
        let gray = png_bytes(png::ColorType::Grayscale, png::BitDepth::Two, 4, 1, &[0b0001_1011], None, None);
        let d = decode_png(&gray, DecodeOptions::FULL).unwrap();
        let px: Vec<u8> = d.picture.first().pixels().map(|p| p.0[0]).collect();
        assert_eq!(px, [0, 85, 170, 255]);

        // Indexed with tRNS.
        let idx = png_bytes(
            png::ColorType::Indexed,
            png::BitDepth::Eight,
            2,
            1,
            &[0, 1],
            Some(&[0]),
            Some(&[1, 2, 3, 4, 5, 6]),
        );
        let d = decode_png(&idx, DecodeOptions::FULL).unwrap();
        assert_eq!(d.picture.first().as_raw(), &[1, 2, 3, 0, 4, 5, 6, 255]);

        // 16-bit RGB keeps full precision.
        let rgb16 =
            png_bytes(png::ColorType::Rgb, png::BitDepth::Sixteen, 1, 1, &[0x12, 0x34, 0, 0, 0xFF, 0xFF], None, None);
        let d = decode_png(&rgb16, DecodeOptions::FULL).unwrap();
        assert_eq!(d.picture.rgba16.as_deref(), Some(&[0x1234, 0, 0xFFFF, 0xFFFF][..]));
        assert_eq!(d.raw, [0x12, 0x34, 0, 0, 0xFF, 0xFF]);
    }

    /// An uncompressed single-strip TIFF of `samples` (little-endian sample bytes).
    fn wide_tiff(w: u32, h: u32, channels: u16, bits: u16, format: u16, samples: &[u8]) -> Vec<u8> {
        use container::tiff::*;
        let mut ifd = Ifd::default();
        ifd.set(Entry::long(TAG_WIDTH, &[w], false));
        ifd.set(Entry::long(TAG_HEIGHT, &[h], false));
        ifd.set(Entry::short(TAG_BITS_PER_SAMPLE, &vec![bits; usize::from(channels)], false));
        ifd.set(Entry::short(TAG_PHOTOMETRIC, &[if channels >= 3 { 2 } else { 1 }], false));
        ifd.set(Entry::short(TAG_SAMPLES_PER_PIXEL, &[channels], false));
        ifd.set(Entry::short(TAG_SAMPLE_FORMAT, &vec![format; usize::from(channels)], false));
        let page = Page {
            ifd,
            layout: vec![Entry::short(TAG_COMPRESSION, &[1], false), Entry::long(TAG_ROWS_PER_STRIP, &[h], false)],
            chunks: vec![samples.to_vec()],
        };
        Tiff { big_endian: false, bigtiff: false, pages: vec![page] }.write().unwrap()
    }

    #[test]
    fn wide_and_float_tiff_samples_convert() {
        // 32-bit float RGB: 0, 0.5, 1 and an out-of-range value that clamps.
        let floats: Vec<u8> = [0.0f32, 0.5, 1.0, 2.0, -1.0, 0.25].iter().flat_map(|f| f.to_le_bytes()).collect();
        let (pic, _) = decode(ImageFormat::Tiff, &wide_tiff(2, 1, 3, 32, 3, &floats), DecodeOptions::FULL).unwrap();
        assert_eq!(pic.first().as_raw(), &[0, 128, 255, 255, 255, 0, 64, 255]);
        assert_eq!(pic.rgba16.as_deref().unwrap()[..4], [0, 32_768, 65_535, 65_535]);
        // 32-bit unsigned gray keeps its top 16 bits.
        let ints: Vec<u8> = [0u32, u32::MAX, 0x8000_0000].iter().flat_map(|v| v.to_le_bytes()).collect();
        let (pic, _) = decode(ImageFormat::Tiff, &wide_tiff(3, 1, 1, 32, 1, &ints), DecodeOptions::FULL).unwrap();
        let gray: Vec<u8> = pic.first().pixels().map(|p| p.0[0]).collect();
        assert_eq!(gray, [0, 255, 128]);
        // Signed samples have no agreed display mapping.
        let signed = wide_tiff(1, 1, 1, 16, 2, &[0, 0x80]);
        assert!(matches!(decode(ImageFormat::Tiff, &signed, DecodeOptions::FULL), Err(CodecError::Unsupported(_))));
    }

    #[test]
    fn truncated_inputs_are_corrupt() {
        let ok = png_bytes(png::ColorType::Rgb, png::BitDepth::Eight, 64, 64, &vec![7; 64 * 64 * 3], None, None);
        let err = decode(ImageFormat::Png, &ok[..ok.len() / 2], DecodeOptions::FULL).unwrap_err();
        assert!(matches!(err, CodecError::Corrupt(_)), "{err:?}");
        assert!(decode(ImageFormat::Jpeg, b"\xFF\xD8\xFF\xE0\x00\x10JFIF", DecodeOptions::FULL).is_err());
        assert!(decode(ImageFormat::WebP, b"RIFF\x10\0\0\0WEBPVP8 ", DecodeOptions::FULL).is_err());
        assert!(decode(ImageFormat::Jxl, &[0xFF, 0x0A, 0x00], DecodeOptions::FULL).is_err());
        assert!(decode(ImageFormat::Tiff, b"II*\0\x08\0\0\0", DecodeOptions::FULL).is_err());
        assert!(decode(ImageFormat::Bmp, b"BM\0\0", DecodeOptions::FULL).is_err());
    }
}
