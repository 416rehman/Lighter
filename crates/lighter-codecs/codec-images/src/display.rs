//! Decoding for on-screen display in the UI process, with pure-Rust decoders only.
//!
//! AVIF and HEIC need native decoders (dav1d-compatible AV1, FFmpeg for HEVC) that only run in
//! sandboxed workers; for those this returns [`DisplayError::NeedsSandbox`] and the caller asks
//! the worker for the codec's preview instead.

use image::RgbaImage;
use lighter_plugin_sdk::CodecError;

use crate::decode::{self, DecodeOptions};
use crate::{ImageFormat, orient, sniff};

/// Bound a decoded comparison to the renderer's texture budget using the codec's
/// premultiplied-alpha box filter. An image already within the limit is moved as-is.
pub fn fit(image: RgbaImage, edge: u32) -> RgbaImage {
    if image.width().max(image.height()) <= edge { image } else { crate::preview::thumbnail(&image, edge.max(1)) }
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
