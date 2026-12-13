//! GIF re-encoding: the lossless optimiser over decoded canvases and, in GPL builds, a shared
//! libimagequant palette for lossy output or for frames with more than 256 colours.

use gif::Repeat;
use lighter_plugin_sdk::common::OutputMode;
use lighter_plugin_sdk::{CodecError, ResolvedConfig};

use crate::codecs::GIF_TRIM;
use crate::container::gif::Optimizer;
use crate::raster::Picture;

/// Keep [start, end) within a single pass of the animation. Each decoded frame
/// is a composited canvas, so removing an earlier frame cannot erase its pixels
/// from the first retained frame. The GIF loop extension remains unchanged.
pub(super) fn trim(pic: &mut Picture, config: &ResolvedConfig) -> Result<bool, CodecError> {
    // GIF stores delays in centiseconds. Snap the two endpoints independently
    // before intersecting with frame times to avoid cumulative rounding errors.
    let start = (config.number(&GIF_TRIM[0]) * 100.0).round() as u64;
    let end = (config.number(&GIF_TRIM[1]) * 100.0).round() as u64;
    if start == 0 && end == 0 {
        return Ok(false);
    }
    if !pic.is_animated() {
        return Err(CodecError::Unsupported("Only animated GIFs can be trimmed.".into()));
    }
    let duration: u64 = pic.frames.iter().map(|f| u64::from(f.delay_ms / 10)).sum();
    if duration == 0 {
        return Err(CodecError::Unsupported("This GIF has no frame timing to trim.".into()));
    }
    if start >= duration {
        return Err(CodecError::Other(format!(
            "Trim start must be before the end of the GIF ({:.2} s).",
            duration as f64 / 100.0
        )));
    }
    let end = if end == 0 { duration } else { end.min(duration) };
    if end <= start {
        return Err(CodecError::Other("Trim end must be later than trim start.".into()));
    }
    if start == 0 && end == duration {
        return Ok(false);
    }
    if config.output_mode() == OutputMode::Overwrite {
        return Err(CodecError::Unsupported("Choose Beside to trim a GIF and keep the original.".into()));
    }
    let mut time = 0;
    pic.frames.retain_mut(|frame| {
        let from = time;
        time += u64::from(frame.delay_ms / 10);
        if from == time {
            // Some GIFs include zero-delay updates between timed frames.
            return from >= start && (from < end || end == duration);
        }
        let overlap = time.min(end).saturating_sub(from.max(start));
        frame.delay_ms = (overlap * 10) as u32;
        overlap != 0
    });
    Ok(true)
}

fn repeat_of(pic: &Picture, plays_once: bool) -> Option<Repeat> {
    // GIF stores repetitions after the first play. Picture counts total plays.
    match (plays_once, pic.loop_count) {
        (true, _) | (_, 1) => None,
        (false, 0) => Some(Repeat::Infinite),
        (false, n) => Some(Repeat::Finite((n - 1).min(65_535) as u16)),
    }
}

fn delay_cs(ms: u32) -> u16 {
    ((ms + 5) / 10).min(u32::from(u16::MAX)) as u16
}

/// Lossless re-encode of the canvases (fails with `Unsupported` if a frame has more than 256
/// colours, which can happen after scaling or compositing).
pub(crate) fn encode_lossless(
    pic: &Picture,
    plays_once: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, CodecError> {
    let mut opt = Optimizer::new(pic.width(), pic.height());
    for f in &pic.frames {
        if cancelled() {
            return Err(CodecError::Cancelled);
        }
        opt.push(f.rgba.as_raw(), delay_cs(f.delay_ms))?;
    }
    opt.finish(repeat_of(pic, plays_once))
}

/// Quantises the frames to at most 256 colours (one reserved for transparency), sharing one
/// palette when it is good enough, and re-encodes. `None` when `quality` cannot be reached.
#[cfg(feature = "engine-gpl")]
pub(crate) fn encode_quantized(
    pic: &Picture,
    plays_once: bool,
    quality: u8,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<(Vec<u8>, Picture)>, CodecError> {
    let (w, h) = (pic.width() as usize, pic.height() as usize);
    let liq = |e: imagequant::Error| match e {
        imagequant::Error::OutOfMemory => {
            CodecError::LimitExceeded("not enough memory to quantise the animation".into())
        }
        other => CodecError::Other(format!("libimagequant: {other}")),
    };
    let mut attr = imagequant::new();
    attr.set_speed(4).map_err(liq)?;
    attr.set_quality(0, quality).map_err(liq)?;
    attr.set_max_colors(if pic.has_alpha() { 255 } else { 256 }).map_err(liq)?;
    let to_rgba = |raw: &[u8]| -> Vec<imagequant::RGBA> {
        raw.chunks_exact(4)
            .map(|p| {
                if p[3] == 0 { imagequant::RGBA::new(0, 0, 0, 0) } else { imagequant::RGBA::new(p[0], p[1], p[2], 255) }
            })
            .collect()
    };
    let mut hist = imagequant::Histogram::new(&attr);
    // A sample of frames is enough to find the palette.
    let step = pic.frames.len().div_ceil(32).max(1);
    for f in pic.frames.iter().step_by(step) {
        if cancelled() {
            return Err(CodecError::Cancelled);
        }
        let pixels = to_rgba(f.rgba.as_raw());
        let mut img = attr.new_image_borrowed(&pixels, w, h, 0.0).map_err(liq)?;
        hist.add_image(&attr, &mut img).map_err(liq)?;
    }
    let mut shared = match hist.quantize(&attr) {
        Ok(r) => r,
        Err(imagequant::Error::QualityTooLow) => return Ok(None),
        Err(e) => return Err(liq(e)),
    };
    let dither = if pic.is_animated() { 0.6 } else { 1.0 };
    shared.set_dithering_level(dither).map_err(liq)?;
    // Frames whose colours differ a lot (fades, scene cuts) cannot share one palette well; each
    // then gets its own, which costs 768 bytes per frame but keeps the quality.
    let per_frame = pic.is_animated() && shared.quantization_quality().is_some_and(|got| got + 5 < quality);
    let mut opt = Optimizer::new(pic.width(), pic.height());
    let mut out_frames = Vec::with_capacity(pic.frames.len());
    let mut prev: Option<(&[u8], Vec<u8>)> = None;
    for f in &pic.frames {
        if cancelled() {
            return Err(CodecError::Cancelled);
        }
        let src = f.rgba.as_raw().as_slice();
        let unchanged = |i: usize| prev.as_ref().is_some_and(|(p, _)| p[i * 4..i * 4 + 4] == src[i * 4..i * 4 + 4]);
        let (palette, idx) = if per_frame {
            // Pixels that keep their previous output do not compete for this frame's palette.
            let pixels: Vec<imagequant::RGBA> = src
                .chunks_exact(4)
                .enumerate()
                .map(|(i, p)| {
                    if unchanged(i) || p[3] == 0 {
                        imagequant::RGBA::new(0, 0, 0, 0)
                    } else {
                        imagequant::RGBA::new(p[0], p[1], p[2], 255)
                    }
                })
                .collect();
            let mut img = attr.new_image_borrowed(&pixels, w, h, 0.0).map_err(liq)?;
            let mut r = match attr.quantize(&mut img) {
                Ok(r) => r,
                Err(imagequant::Error::QualityTooLow) => return Ok(None),
                Err(e) => return Err(liq(e)),
            };
            r.set_dithering_level(dither).map_err(liq)?;
            r.remapped(&mut img).map_err(liq)?
        } else {
            let pixels = to_rgba(src);
            let mut img = attr.new_image_borrowed(&pixels, w, h, 0.0).map_err(liq)?;
            shared.remapped(&mut img).map_err(liq)?
        };
        let mut canvas = Vec::with_capacity(w * h * 4);
        for (i, &k) in idx.iter().enumerate() {
            // Unchanged source pixels keep their output so dithering does not make still areas
            // shimmer, and the optimizer can skip them.
            if let Some((_, out)) = prev.as_ref().filter(|_| unchanged(i)) {
                canvas.extend_from_slice(&out[i * 4..i * 4 + 4]);
                continue;
            }
            let c = palette.get(usize::from(k)).copied().unwrap_or(imagequant::RGBA::new(0, 0, 0, 0));
            if c.a < 128 || src[i * 4 + 3] == 0 {
                canvas.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                canvas.extend_from_slice(&[c.r, c.g, c.b, 255]);
            }
        }
        opt.push(&canvas, delay_cs(f.delay_ms))?;
        prev = Some((src, canvas.clone()));
        out_frames.push(crate::raster::Frame {
            rgba: image::RgbaImage::from_raw(w as u32, h as u32, canvas)
                .ok_or_else(|| CodecError::Other("quantised frame has the wrong size".into()))?,
            delay_ms: f.delay_ms,
        });
    }
    let data = opt.finish(repeat_of(pic, plays_once))?;
    let decoded = Picture { frames: out_frames, loop_count: pic.loop_count, rgba16: None, meta: pic.meta.clone() };
    Ok(Some((data, decoded)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::gif::tests::sample_animation;
    use crate::decode::{DecodeOptions, decode};
    use lighter_plugin_sdk::{InputSource, NullSink, OutputData, ParamValue};

    fn never() -> bool {
        false
    }

    fn range(start: f64, end: f64) -> ResolvedConfig {
        ResolvedConfig::new().with("trim_start", ParamValue::Number(start)).with("trim_end", ParamValue::Number(end))
    }

    fn animation(n: usize) -> Picture {
        decode(crate::ImageFormat::Gif, &sample_animation(n, true), DecodeOptions::FULL).unwrap().0
    }

    #[test]
    fn trim_clips_boundary_frames_on_the_centisecond_and_preserves_canvases() {
        let original = animation(6);
        let mut pic = original.clone();
        assert!(trim(&mut pic, &range(0.07, 0.23)).unwrap());
        let out = encode_lossless(&pic, false, &never).unwrap();
        let (back, traits) = decode(crate::ImageFormat::Gif, &out, DecodeOptions::FULL).unwrap();
        assert!(!traits.plays_once);
        assert_eq!(back.loop_count, 0);
        assert_eq!(back.frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(), [30, 50, 50, 30]);
        for (frame, reference) in back.frames.iter().zip(&original.frames[1..5]) {
            assert!(frame.rgba == reference.rgba);
        }
        let mut single = original.clone();
        assert!(trim(&mut single, &range(0.09, 0.10)).unwrap());
        assert_eq!(single.frames.len(), 1);
        assert_eq!(single.frames[0].delay_ms, 10);
        assert!(single.first() == &original.frames[1].rgba);
    }

    #[test]
    fn trim_accepts_open_end_and_preserves_zero_delay_updates() {
        let mut pic = animation(4);
        pic.frames[1].delay_ms = 0;
        pic.frames[2].delay_ms = 220;
        assert!(trim(&mut pic, &range(0.03, 0.0)).unwrap());
        assert_eq!(pic.frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(), [20, 0, 220, 50]);
    }

    #[test]
    fn trim_validates_before_editing_and_ignores_full_ranges() {
        let mut pic = animation(3);
        for cfg in [range(0.0, 0.0), range(0.0, 0.15), range(0.0, 12.0)] {
            assert!(!trim(&mut pic, &cfg).unwrap());
        }
        for cfg in [range(0.05, 0.05), range(0.12, 0.11), range(0.15, 0.0), range(0.20, 0.45)] {
            assert!(trim(&mut pic, &cfg).is_err());
        }
        let overwrite = range(0.01, 0.12).with("output", ParamValue::Enum(1));
        assert!(matches!(trim(&mut pic, &overwrite), Err(CodecError::Unsupported(s)) if s.contains("Beside")));
        assert_eq!(pic.frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(), [50, 50, 50]);
        assert!(trim(&mut animation(1), &range(0.01, 0.0)).is_err());
        for frame in &mut pic.frames {
            frame.delay_ms = 0;
        }
        assert!(trim(&mut pic, &range(0.01, 0.0)).is_err());
    }

    #[test]
    fn explicit_trim_survives_a_larger_optimized_palette() {
        // Both source frames use two colours. The optimizer marks the unchanged
        // centre pixel transparent, requiring an extra palette entry.
        let mut src = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut src, 3, 1, &[255, 255, 255, 0, 0, 0]).unwrap();
            for pixels in [vec![0, 0, 0], vec![1, 0, 1]] {
                encoder
                    .write_frame(&gif::Frame {
                        width: 3,
                        height: 1,
                        buffer: pixels.into(),
                        delay: 10,
                        ..Default::default()
                    })
                    .unwrap();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("two.gif", src, dir.path());
        let cfg = range(0.04, 0.16).with("intensity", ParamValue::Enum(0));
        let out = crate::engine::compress(crate::ImageFormat::Gif, &input, &cfg, &NullSink).unwrap();
        assert!(out.transformed);
        assert!(out.len().unwrap() > input.len());
        let OutputData::Bytes(data) = out.data else { panic!("expected GIF bytes") };
        let (back, _) = decode(crate::ImageFormat::Gif, &data, DecodeOptions::FULL).unwrap();
        assert_eq!(back.frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(), [60, 60]);
    }

    #[test]
    fn duration_only_edits_are_published_even_without_byte_savings_and_keep_repeat_mode() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = range(0.01, 0.0).with("intensity", ParamValue::Enum(0));
        for (once, loops, repeat) in [
            (true, 1, None),
            (false, 2, Some(Repeat::Finite(1))),
            (false, 4, Some(Repeat::Finite(3))),
            (false, 65_536, Some(Repeat::Finite(65_535))),
            (false, 0, Some(Repeat::Infinite)),
        ] {
            let mut pic = animation(3);
            pic.loop_count = loops;
            let original = encode_lossless(&pic, once, &never).unwrap();
            let input = InputSource::from_bytes("trim.gif", original, dir.path());
            let out = crate::engine::compress(crate::ImageFormat::Gif, &input, &cfg, &NullSink).unwrap();
            assert!(out.transformed);
            assert_eq!(out.len().unwrap(), input.len());
            let OutputData::Bytes(data) = out.data else { panic!("expected GIF bytes") };
            let info = crate::container::gif::decode(&data, |_, _| Ok(())).unwrap();
            assert_eq!(info.repeat, repeat);
            let (back, traits) = decode(crate::ImageFormat::Gif, &data, DecodeOptions::FULL).unwrap();
            assert_eq!(back.loop_count, loops);
            assert_eq!(traits.plays_once, once);
            assert_eq!(back.frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(), [40, 50, 50]);
        }
    }

    #[test]
    fn lossless_reencode_preserves_every_canvas() {
        let src = sample_animation(6, true);
        let (pic, _) = decode(crate::ImageFormat::Gif, &src, DecodeOptions::FULL).unwrap();
        let out = encode_lossless(&pic, false, &never).unwrap();
        let (back, _) = decode(crate::ImageFormat::Gif, &out, DecodeOptions::FULL).unwrap();
        assert_eq!(back.frames.len(), pic.frames.len());
        for (a, b) in back.frames.iter().zip(&pic.frames) {
            assert!(a.rgba == b.rgba);
        }
    }

    #[cfg(feature = "engine-gpl")]
    #[test]
    fn quantised_animation_is_close() {
        let frames = (0..5)
            .map(|i| crate::raster::Frame {
                rgba: image::RgbaImage::from_fn(64, 48, |x, y| {
                    image::Rgba([(x * 4) as u8, (y * 5) as u8, (i * 40) as u8, 255])
                }),
                delay_ms: 50,
            })
            .collect();
        let pic = Picture { frames, loop_count: 0, rgba16: None, meta: crate::meta::Metadata::new() };
        let (data, decoded) = encode_quantized(&pic, false, 90, &never).unwrap().unwrap();
        let (back, _) = decode(crate::ImageFormat::Gif, &data, DecodeOptions::FULL).unwrap();
        assert_eq!(back.frames.len(), 5);
        assert!(back.frames[3].rgba == decoded.frames[3].rgba);
        assert!(crate::quality::ssimulacra2(&pic.frames[3].rgba, &back.frames[3].rgba) > 50.0);
    }
}
