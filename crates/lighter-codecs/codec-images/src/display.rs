//! Decoding for on-screen display in the UI process, with pure-Rust decoders only.
//!
//! AVIF and HEIC need native decoders (dav1d-compatible AV1, FFmpeg for HEVC) that only run in
//! sandboxed workers; for those this returns [`DisplayError::NeedsSandbox`] and the caller asks
//! the worker for the codec's preview instead.

use image::RgbaImage;
use lighter_plugin_sdk::CodecError;

use crate::decode::{self, DecodeOptions};
use crate::{ImageFormat, orient, sniff};

const MAX_GIF_PREVIEW_PIXELS: u64 = 16 << 20;

/// Read the display dimensions from a bounded header without decoding a frame.
/// A missing or truncated header leaves the resize controls usable without an estimate.
pub fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    use crate::container::{jpeg, png, riff};
    use crate::meta::exif;

    if bytes.starts_with(&[0xff, 0xd8]) {
        let info = jpeg::parse(bytes).ok()?;
        return Some(orient::oriented_size(info.width, info.height, info.metadata().orientation));
    }
    let size = imagesize::blob_size(bytes).ok()?;
    let (w, h) = (u32::try_from(size.width).ok()?, u32::try_from(size.height).ok()?);
    let metadata = if bytes.starts_with(png::SIGNATURE) {
        png::chunks(bytes).ok().and_then(|chunks| chunks.into_iter().find(|c| &c.name == b"eXIf").map(|c| c.data))
    } else if bytes.starts_with(b"RIFF") {
        riff::chunks(bytes).ok().and_then(|chunks| riff::metadata(&chunks).1)
    } else {
        Some(bytes)
    };
    let orientation = metadata.and_then(exif::tiff_payload).and_then(exif::orientation).unwrap_or(1);
    (w > 0 && h > 0).then(|| orient::oriented_size(w, h, orientation))
}

/// Bound a decoded comparison to the renderer's texture budget using the codec's
/// premultiplied-alpha box filter. An image already within the limit is moved as-is.
pub fn fit(image: RgbaImage, edge: u32) -> RgbaImage {
    if image.width().max(image.height()) <= edge { image } else { crate::preview::thumbnail(&image, edge.max(1)) }
}

/// Stream the composited frames of a GIF without retaining the full animation.
/// The callback receives each display time in milliseconds. Zero plays means loop forever.
pub fn gif_frames(
    data: &[u8],
    edge: u32,
    mut show: impl FnMut(RgbaImage, u32) -> Result<(), CodecError>,
) -> Result<u32, CodecError> {
    if !matches!(sniff::detect(data), Some((ImageFormat::Gif, _))) {
        return Err(CodecError::Unsupported("Expected a GIF".into()));
    }
    let (w, h) = dimensions(data).ok_or_else(|| CodecError::Corrupt("Invalid GIF dimensions".into()))?;
    // The UI decoder allocates a full canvas even for a thumbnail.
    if u64::from(w) * u64::from(h) > MAX_GIF_PREVIEW_PIXELS {
        return Err(CodecError::LimitExceeded("GIF canvas too large for playback".into()));
    }
    let mut animated = false;
    let info = crate::container::gif::decode(data, |index, canvas| {
        animated |= index > 0;
        let image = RgbaImage::from_raw(w, h, canvas.rgba.to_vec())
            .ok_or_else(|| CodecError::Corrupt("Invalid GIF frame".into()))?;
        show(fit(image, edge), u32::from(canvas.delay_cs) * 10)
    })?;
    Ok(if animated { info.plays() } else { 1 })
}

/// Why an image could not be decoded for display.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DisplayError {
    /// The format needs a native decoder that runs only in the sandboxed worker.
    #[error("{0} images are decoded in the sandboxed worker; request the codec preview instead")]
    NeedsSandbox(&'static str),
    /// Not a raster format this crate reads.
    #[error("not a supported raster image")]
    Unsupported,
    /// The file is malformed or truncated.
    #[error("image is damaged: {0}")]
    Corrupt(String),
    /// Dimensions or memory exceed the safety limits.
    #[error("{0}")]
    LimitExceeded(String),
}

impl From<CodecError> for DisplayError {
    fn from(e: CodecError) -> Self {
        match e {
            CodecError::LimitExceeded(m) => DisplayError::LimitExceeded(m),
            CodecError::Unsupported(_) | CodecError::EngineUnavailable(_) => DisplayError::Unsupported,
            other => DisplayError::Corrupt(other.message().to_owned()),
        }
    }
}

/// Decodes the first frame of `bytes` to RGBA8 in display orientation (EXIF orientation
/// applied). The format is detected from the content; `ext` (with or without a dot) only breaks
/// ties for headerless data.
pub fn decode_for_display(bytes: &[u8], ext: &str) -> Result<RgbaImage, DisplayError> {
    let format = match sniff::detect(bytes) {
        Some((f, _)) => f,
        None => ImageFormat::from_extension(ext.trim_start_matches('.')).ok_or(DisplayError::Unsupported)?,
    };
    match format {
        ImageFormat::Avif => return Err(DisplayError::NeedsSandbox("AVIF")),
        ImageFormat::Heic => return Err(DisplayError::NeedsSandbox("HEIC")),
        _ => {}
    }
    let (mut pic, _) = decode::decode(format, bytes, DecodeOptions::FIRST_FRAME)?;
    let orientation = decode::display_orientation(&pic);
    let frame = pic.frames.swap_remove(0).rgba;
    Ok(if (2..=8).contains(&orientation) { orient::apply_rgba(&frame, orientation) } else { frame })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gif_preview_preserves_motion_timing_and_repeat() {
        use crate::container::gif::tests::sample_animation;

        let mut seen = Vec::new();
        let count = gif_frames(&sample_animation(3, true), 16, |image, delay| {
            assert_eq!(delay, 50);
            assert_eq!(image.dimensions(), (16, 12));
            seen.push(image);
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 0);
        assert_eq!(seen.len(), 3);
        assert_ne!(seen[0], seen[1]);
        assert_eq!(gif_frames(&sample_animation(1, false), 16, |_, _| Ok(())).unwrap(), 1);
        let mut large = sample_animation(2, false);
        large[6..10].fill(0xff);
        assert!(matches!(gif_frames(&large, 16, |_, _| Ok(())), Err(CodecError::LimitExceeded(_))));
    }

    #[test]
    fn decodes_png_and_refuses_native_only_formats() {
        let img = RgbaImage::from_fn(5, 3, |x, y| image::Rgba([x as u8 * 40, y as u8 * 60, 7, 255]));
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png, 5, 3);
            enc.set_color(png::ColorType::Rgba);
            enc.write_header().unwrap().write_image_data(img.as_raw()).unwrap();
        }
        assert_eq!(decode_for_display(&png, "png").unwrap(), img);

        let avif = crate::container::heif::build::single(b"avif", b"av01", vec![0; 8], Vec::new()).write();
        assert_eq!(decode_for_display(&avif, "avif"), Err(DisplayError::NeedsSandbox("AVIF")));
        assert_eq!(decode_for_display(b"hello", "txt"), Err(DisplayError::Unsupported));
        assert!(matches!(decode_for_display(&png[..40], "png"), Err(DisplayError::Corrupt(_))));
    }
}
