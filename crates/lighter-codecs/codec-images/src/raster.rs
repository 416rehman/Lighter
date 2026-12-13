//! The decoded form every engine works from: composited RGBA frames plus metadata.

use image::RgbaImage;

use crate::meta::Metadata;
use crate::orient;

/// One composited, full-canvas frame of an animation.
#[derive(Debug, Clone)]
pub(crate) struct Frame {
    pub rgba: RgbaImage,
    /// Display time in milliseconds (0 for stills).
    pub delay_ms: u32,
}

/// A decoded image.
#[derive(Debug, Clone)]
pub(crate) struct Picture {
    /// At least one frame; more than one for animations. All frames share the canvas size.
    pub frames: Vec<Frame>,
    /// Number of times an animation plays; 0 means forever.
    pub loop_count: u32,
    /// The first frame at 16 bits per sample (RGBA, row-major) when the source had more than
    /// 8 bits per sample, so lossless targets can keep full precision.
    pub rgba16: Option<Vec<u16>>,
    pub meta: Metadata,
}

impl Picture {
    pub(crate) fn still(rgba: RgbaImage, meta: Metadata) -> Self {
        Self { frames: vec![Frame { rgba, delay_ms: 0 }], loop_count: 0, rgba16: None, meta }
    }

    pub(crate) fn first(&self) -> &RgbaImage {
        &self.frames[0].rgba
    }

    pub(crate) fn width(&self) -> u32 {
        self.first().width()
    }

    pub(crate) fn height(&self) -> u32 {
        self.first().height()
    }

    pub(crate) fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }

    /// True when any frame has a pixel that is not fully opaque.
    pub(crate) fn has_alpha(&self) -> bool {
        self.frames.iter().any(|f| has_alpha(&f.rgba))
    }

    /// True when every frame is neutral gray (R = G = B).
    pub(crate) fn is_gray(&self) -> bool {
        self.frames.iter().all(|f| is_gray(&f.rgba))
    }

    /// Rotates all frames to display orientation and records orientation 1.
    pub(crate) fn bake_orientation(&mut self) {
        let o = self.meta.orientation;
        if !(2..=8).contains(&o) {
            self.meta.orientation = 1;
            return;
        }
        let (w, h) = (self.width(), self.height());
        for frame in &mut self.frames {
            frame.rgba = orient::apply_rgba(&frame.rgba, o);
        }
        if let Some(hi) = self.rgba16.take() {
            self.rgba16 = Some(orient::apply::<u16, 4>(&hi, w, h, o).0);
        }
        self.meta.orientation = 1;
    }
}

pub(crate) fn has_alpha(img: &RgbaImage) -> bool {
    img.as_raw().chunks_exact(4).any(|p| p[3] != 255)
}

pub(crate) fn is_gray(img: &RgbaImage) -> bool {
    img.as_raw().chunks_exact(4).all(|p| p[0] == p[1] && p[1] == p[2])
}

/// Counts distinct RGBA colours, stopping once `limit` is exceeded.
pub(crate) fn count_colors(img: &RgbaImage, limit: usize) -> Option<usize> {
    let mut seen = std::collections::HashSet::with_capacity(limit.min(4096) + 1);
    for p in img.as_raw().chunks_exact(4) {
        seen.insert(u32::from_ne_bytes([p[0], p[1], p[2], p[3]]));
        if seen.len() > limit {
            return None;
        }
    }
    Some(seen.len())
}

/// Rounds a 16-bit sample to 8 bits.
pub(crate) fn to_8bit(v: u16) -> u8 {
    ((u32::from(v) * 255 + 32_767) / 65_535) as u8
}

/// True when 16-bit samples carry no information beyond 8 bits.
pub(crate) fn is_8bit_exact(samples16: &[u16]) -> bool {
    samples16.iter().all(|&v| v % 257 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_alpha_colours_and_gray() {
        let mut img = RgbaImage::new(2, 1);
        img.as_mut().copy_from_slice(&[255, 0, 0, 0, 10, 20, 30, 255]);
        assert!(has_alpha(&img));
        assert_eq!(count_colors(&img, 10), Some(2));
        assert_eq!(count_colors(&img, 1), None);
        assert!(!is_gray(&img));
    }

    #[test]
    fn bit_depth_conversions() {
        let wide: Vec<u16> = [0u16, 1, 128, 255].iter().map(|v| v * 257).collect();
        assert_eq!(wide, [0, 257, 128 * 257, 65_535]);
        assert!(is_8bit_exact(&wide));
        assert_eq!(wide.iter().map(|&v| to_8bit(v)).collect::<Vec<_>>(), [0, 1, 128, 255]);
        assert_eq!((to_8bit(32_767), to_8bit(32_768)), (127, 128));
        assert!(!is_8bit_exact(&[1000]));
    }

    #[test]
    fn baking_orientation_rotates_frames() {
        let mut img = RgbaImage::new(3, 2);
        img.put_pixel(0, 0, image::Rgba([9, 9, 9, 255]));
        let mut meta = Metadata::new();
        meta.orientation = 6;
        let mut pic = Picture::still(img, meta);
        pic.rgba16 = Some(vec![7; 3 * 2 * 4]);
        pic.bake_orientation();
        assert_eq!((pic.width(), pic.height()), (2, 3));
        assert_eq!(pic.meta.orientation, 1);
        // Top-left moves to the top-right corner after a clockwise quarter turn.
        assert_eq!(pic.first().get_pixel(1, 0).0, [9, 9, 9, 255]);
    }
}
