//! Tile previews sent to the UI from the codec's own decode (no second decode).
//!
//! The UI chooses the size (`__preview_px`): pixels the codec already holds
//! are area-averaged down to that long edge, and nothing is sent when no one shows previews.

use std::borrow::Cow;

use image::RgbaImage;
use lighter_plugin_sdk::{Preview, ProgressSink};

use crate::orient;

/// Sends a display-oriented preview of `img` (stored orientation `orientation`) whose long
/// edge is at most `edge`. Does nothing when `edge` is `None` (no viewer: CLI, API calls).
pub(crate) fn emit(sink: &dyn ProgressSink, img: &RgbaImage, orientation: u8, edge: Option<u32>) {
    let Some(edge) = edge else { return };
    let small =
        if img.width() <= edge && img.height() <= edge { Cow::Borrowed(img) } else { Cow::Owned(thumbnail(img, edge)) };
    let shown =
        if (2..=8).contains(&orientation) { Cow::Owned(orient::apply_rgba(&small, orientation)) } else { small };
    sink.preview(Preview::Rgba { width: shown.width(), height: shown.height(), pixels: shown.as_raw() });
}

/// Area-averaged downscale so the long edge is at most `edge`, averaging in premultiplied alpha
/// so transparent pixels do not darken edges.
pub(crate) fn thumbnail(img: &RgbaImage, edge: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w <= edge && h <= edge {
        return img.clone();
    }
    let scale = f64::from(edge) / f64::from(w.max(h));
    let ow = ((f64::from(w) * scale).round() as u32).clamp(1, edge);
    let oh = ((f64::from(h) * scale).round() as u32).clamp(1, edge);
    let (w_us, h_us, ow_us, oh_us) = (w as usize, h as usize, ow as usize, oh as usize);
    let src = img.as_raw();
    let mut out = RgbaImage::new(ow, oh);
    // Column spans are the same for every output row.
    let spans: Vec<(usize, usize)> =
        (0..ow_us).map(|ox| (ox * w_us / ow_us, ((ox + 1) * w_us / ow_us).max(ox * w_us / ow_us + 1))).collect();
    let mut acc = vec![[0u64; 4]; ow_us];
    let dst = out.as_mut();
    for oy in 0..oh_us {
        let y0 = oy * h_us / oh_us;
        let y1 = ((oy + 1) * h_us / oh_us).max(y0 + 1);
        acc.iter_mut().for_each(|a| *a = [0; 4]);
        for y in y0..y1 {
            let row = &src[y * w_us * 4..(y + 1) * w_us * 4];
            for (a, &(x0, x1)) in acc.iter_mut().zip(&spans) {
                for p in row[x0 * 4..x1 * 4].chunks_exact(4) {
                    let alpha = u64::from(p[3]);
                    a[0] += u64::from(p[0]) * alpha;
                    a[1] += u64::from(p[1]) * alpha;
                    a[2] += u64::from(p[2]) * alpha;
                    a[3] += alpha;
                }
            }
        }
        for (ox, (a, &(x0, x1))) in acc.iter().zip(&spans).enumerate() {
            let n = ((x1 - x0) * (y1 - y0)) as u64;
            let px = &mut dst[(oy * ow_us + ox) * 4..(oy * ow_us + ox) * 4 + 4];
            if a[3] == 0 {
                px.copy_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            for c in 0..3 {
                px[c] = ((a[c] + a[3] / 2) / a[3]).min(255) as u8;
            }
            px[3] = ((a[3] + n / 2) / n) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Capture(Mutex<Vec<(u32, u32, Vec<u8>)>>);
    impl ProgressSink for Capture {
        fn progress(&self, _: u8) {}
        fn preview(&self, p: Preview<'_>) {
            if let Preview::Rgba { width, height, pixels } = p {
                self.0.lock().unwrap().push((width, height, pixels.to_vec()));
            }
        }
    }

    #[test]
    fn preview_is_bounded_and_oriented() {
        let mut img = RgbaImage::from_pixel(1000, 400, image::Rgba([200, 100, 50, 255]));
        img.put_pixel(0, 0, image::Rgba([0, 0, 0, 255]));
        let sink = Capture::default();
        emit(&sink, &img, 6, Some(256));
        emit(&sink, &img, 1, Some(4096));
        emit(&sink, &img, 1, None);
        let got = sink.0.lock().unwrap();
        assert_eq!(got.len(), 2, "no preview without a requested size");
        let (w, h, px) = &got[0];
        assert_eq!((*w, *h), (102, 256));
        assert_eq!(px.len(), (w * h * 4) as usize);
        assert_eq!(&px[(w * 20 + 50) as usize * 4..][..4], &[200, 100, 50, 255]);
        // Never upscaled.
        assert_eq!((got[1].0, got[1].1), (1000, 400));
        assert_eq!(&got[1].2, img.as_raw());
    }

    #[test]
    fn transparent_pixels_do_not_darken() {
        let mut img = RgbaImage::new(512, 512);
        for (x, _, p) in img.enumerate_pixels_mut() {
            *p = if x % 2 == 0 { image::Rgba([255, 255, 255, 255]) } else { image::Rgba([0, 0, 0, 0]) };
        }
        let t = thumbnail(&img, 256);
        assert_eq!(t.get_pixel(10, 10).0, [255, 255, 255, 128]);
    }
}
