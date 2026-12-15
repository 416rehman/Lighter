//! Aspect-preserving raster edits, target-size scaling and bounds for embedded pictures.

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::RgbaImage;
use lighter_plugin_sdk::CodecError;
#[cfg(feature = "engine-native")]
pub(crate) use lighter_plugin_sdk::resize::Plan;
pub(crate) use lighter_plugin_sdk::resize::{Request, scaled_size};

use crate::limits;

use crate::raster::{Picture, count_colors};

/// Pictures with at most this many colours are graphics.
const GRAPHIC_COLORS: usize = 4096;

/// Resize of an RGBA8 image in premultiplied alpha with the chosen filter.
fn resample(img: &RgbaImage, width: u32, height: u32, filter: FilterType, crop: bool) -> Result<RgbaImage, CodecError> {
    if img.dimensions() == (width, height) {
        return Ok(img.clone());
    }
    let src = ImageRef::new(img.width(), img.height(), img.as_raw(), PixelType::U8x4)
        .map_err(|e| CodecError::Other(format!("resize source: {e}")))?;
    let mut dst = Image::new(width, height, PixelType::U8x4);
    let mut options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter)).use_alpha(true);
    if crop {
        options = options.fit_into_destination(Some((0.5, 0.5)));
    }
    Resizer::new().resize(&src, &mut dst, &options).map_err(|e| CodecError::Other(format!("resize failed: {e}")))?;
    Ok(RgbaImage::from_raw(width, height, dst.into_vec()).expect("resizer output matches its size"))
}

/// Scales every frame of `pic` by `scale` (0 < scale < 1). Full-precision data is dropped:
/// resampling is lossy anyway. Photographs get Lanczos3; graphics (at most [`GRAPHIC_COLORS`]
/// colours) are area-averaged, which leaves no ringing around their hard edges for the palette
/// and lossless encoders to pay for.
pub(crate) fn scale_picture(pic: &mut Picture, scale: f64) -> Result<(), CodecError> {
    resize_picture(pic, scaled_size(pic.width(), pic.height(), scale), false)
}

/// Crop directly in the resampler, without allocating a full enlarged canvas.
/// All frames share the same displayed aperture and keep their timing.
pub(crate) fn resize_picture(pic: &mut Picture, (w, h): (u32, u32), crop: bool) -> Result<(), CodecError> {
    if (w, h) == (pic.width(), pic.height()) {
        return Ok(());
    }
    limits::check_dimensions(w, h)?;
    if pic.frames.len() > 1 {
        limits::check_animation(w, h, pic.frames.len())?;
    }
    // Budget the source, destination and resampler scratch before allocating.
    limits::check_memory(w, h, 16)?;
    limits::check_frames_memory(w, h, pic.frames.len(), 8)?;
    let filter = match count_colors(pic.first(), GRAPHIC_COLORS) {
        Some(_) => FilterType::Box,
        None => FilterType::Lanczos3,
    };
    for frame in &mut pic.frames {
        frame.rgba = resample(&frame.rgba, w, h, filter, crop)?;
    }
    pic.rgba16 = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::Metadata;

    #[test]
    fn scales_frames_and_keeps_flat_colour() {
        let img = RgbaImage::from_pixel(400, 300, image::Rgba([40, 80, 120, 255]));
        let mut pic = Picture::still(img, Metadata::new());
        pic.rgba16 = Some(vec![0; 400 * 300 * 4]);
        scale_picture(&mut pic, 0.5).unwrap();
        assert_eq!((pic.width(), pic.height()), (200, 150));
        assert!(pic.rgba16.is_none());
        assert_eq!(pic.first().get_pixel(100, 75).0, [40, 80, 120, 255]);
        assert_eq!(scaled_size(3, 1, 0.1), (1, 1));
    }

    #[test]
    fn graphics_shrink_without_ringing() {
        // Hard-edged bars in two mid greys: area averaging stays between them, where Lanczos3
        // would overshoot on both sides of every edge.
        let bars = RgbaImage::from_fn(300, 200, |x, _| {
            let v = if (x / 7) % 2 == 0 { 64 } else { 192 };
            image::Rgba([v, v, v, 255])
        });
        let mut pic = Picture::still(bars.clone(), Metadata::new());
        scale_picture(&mut pic, 0.37).unwrap();
        assert!(pic.first().pixels().all(|p| (64..=192).contains(&p.0[0])));
        let lanczos = resample(&bars, pic.width(), pic.height(), FilterType::Lanczos3, false).unwrap();
        assert!(lanczos.pixels().any(|p| !(64..=192).contains(&p.0[0])), "the bars ring under Lanczos3");
    }
}
