//! Preview wire formats of `web/README.md`, and the monitor a session's previews are sized for.
//!
//! The core sizes previews from the file count and the viewer's monitor
//! ([`lighter_core::preview::preview_edge`]); the page asks for `?edge=` from the same formula for
//! the final count, and stored previews larger than that are area-averaged down here.

use lighter_core::session::PreviewData;

/// Waveform buckets the page draws.
pub(crate) const PEAK_BUCKETS: usize = 256;
/// Largest preview edge a client may ask for.
pub(crate) const MAX_EDGE: u32 = 4096;

/// The `screen` part: the viewer's monitor in device pixels (screen size × devicePixelRatio).
/// Non-finite or tiny values mean 1920 × 1080; huge ones are capped.
pub(crate) fn work_area(width: f64, height: f64) -> (u32, u32) {
    let ok = |v: f64| v.is_finite() && v >= 64.0;
    if !ok(width) || !ok(height) {
        return (1920, 1080);
    }
    (width.min(32_768.0) as u32, height.min(32_768.0) as u32)
}

/// A preview in the format the page reads.
pub(crate) enum Encoded {
    /// `application/vnd.lighter.rgba`: u16 LE width, u16 LE height, RGBA8.
    Rgba(Vec<u8>),
    /// `application/vnd.lighter.peaks`: 256 waveform peaks.
    Peaks(Vec<u8>),
    /// `application/json` page size in points.
    Page { width_pt: f32, height_pt: f32, pages: u32 },
}

/// Encodes a stored preview; RGBA larger than `edge` on its long side is scaled down.
pub(crate) fn encode(preview: &PreviewData, edge: Option<u32>) -> Option<Encoded> {
    match preview {
        PreviewData::Rgba { width, height, pixels } => {
            let (w, h) = (*width as usize, *height as usize);
            if w == 0 || h == 0 || pixels.len() < w * h * 4 {
                return None;
            }
            let edge = edge.unwrap_or(MAX_EDGE).clamp(1, MAX_EDGE) as usize;
            let src = &pixels[..w * h * 4];
            let (out_w, out_h, data) = if w.max(h) > edge {
                let scale = edge as f64 / w.max(h) as f64;
                let ow = ((w as f64 * scale).round() as usize).clamp(1, edge);
                let oh = ((h as f64 * scale).round() as usize).clamp(1, edge);
                (ow, oh, area_average(src, w, h, ow, oh))
            } else {
                (w, h, src.to_vec())
            };
            let (Ok(ow), Ok(oh)) = (u16::try_from(out_w), u16::try_from(out_h)) else { return None };
            let mut out = Vec::with_capacity(4 + data.len());
            out.extend_from_slice(&ow.to_le_bytes());
            out.extend_from_slice(&oh.to_le_bytes());
            out.extend_from_slice(&data);
            Some(Encoded::Rgba(out))
        }
        PreviewData::Waveform { peaks } => (!peaks.is_empty()).then(|| Encoded::Peaks(resample_peaks(peaks))),
        PreviewData::PageAspect { width_pt, height_pt, pages } => (*width_pt > 0.0 && *height_pt > 0.0)
            .then_some(Encoded::Page { width_pt: *width_pt, height_pt: *height_pt, pages: *pages }),
    }
}

/// Box filter from `w × h` RGBA down to `ow × oh`: each output pixel averages its source block.
fn area_average(src: &[u8], w: usize, h: usize, ow: usize, oh: usize) -> Vec<u8> {
    let span = |i: usize, n: usize, out: usize| {
        let a = (i * n / out).min(n - 1);
        let b = ((i + 1) * n / out).clamp(a + 1, n);
        (a, b)
    };
    let mut out = vec![0u8; ow * oh * 4];
    for y in 0..oh {
        let (y0, y1) = span(y, h, oh);
        for x in 0..ow {
            let (x0, x1) = span(x, w, ow);
            let mut sum = [0u64; 4];
            for sy in y0..y1 {
                for px in src[(sy * w + x0) * 4..(sy * w + x1) * 4].chunks_exact(4) {
                    for (s, &v) in sum.iter_mut().zip(px) {
                        *s += u64::from(v);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            let o = (y * ow + x) * 4;
            for (d, s) in out[o..o + 4].iter_mut().zip(sum) {
                *d = ((s + n / 2) / n) as u8;
            }
        }
    }
    out
}

/// Peaks at exactly [`PEAK_BUCKETS`] buckets (the max of each source span; repeated when
/// stretching).
fn resample_peaks(peaks: &[u8]) -> Vec<u8> {
    let n = peaks.len();
    if n == PEAK_BUCKETS {
        return peaks.to_vec();
    }
    (0..PEAK_BUCKETS)
        .map(|j| {
            let a = (j * n / PEAK_BUCKETS).min(n - 1);
            let b = ((j + 1) * n / PEAK_BUCKETS).clamp(a + 1, n);
            peaks[a..b].iter().copied().max().unwrap_or(0)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn work_areas_are_sanitized() {
        assert_eq!(work_area(f64::NAN, 5.0), (1920, 1080));
        assert_eq!(work_area(-1.0, 1080.0), (1920, 1080));
        assert_eq!(work_area(2560.0, 1440.0), (2560, 1440));
        assert_eq!(work_area(1e9, 1e9), (32_768, 32_768));
    }

    #[test]
    fn rgba_is_area_averaged_to_the_edge() {
        let (w, h) = (8u32, 4u32);
        let mut px = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let v = if x % 2 == 0 { 0 } else { 200 };
                px.extend_from_slice(&[v, v, v, 255 - y as u8]);
            }
        }
        let p = PreviewData::Rgba { width: w, height: h, pixels: Arc::from(px) };
        let Some(Encoded::Rgba(out)) = encode(&p, Some(4)) else { panic!("rgba") };
        assert_eq!(u16::from_le_bytes([out[0], out[1]]), 4);
        assert_eq!(u16::from_le_bytes([out[2], out[3]]), 2);
        assert_eq!(out.len(), 4 + 4 * 2 * 4);
        assert!(out[4..].chunks_exact(4).all(|p| p[0] == 100));
        let Some(Encoded::Rgba(same)) = encode(&p, None) else { panic!("rgba") };
        assert_eq!(same.len(), 4 + 8 * 4 * 4);
    }

    #[test]
    fn peaks_are_resampled_to_256() {
        let p = PreviewData::Waveform { peaks: Arc::from(vec![1u8, 9, 3, 7]) };
        let Some(Encoded::Peaks(out)) = encode(&p, None) else { panic!("peaks") };
        assert_eq!(out.len(), PEAK_BUCKETS);
        assert_eq!(out[0], 1);
        assert_eq!(out[255], 7);
        let long: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        let p = PreviewData::Waveform { peaks: Arc::from(long) };
        let Some(Encoded::Peaks(out)) = encode(&p, None) else { panic!("peaks") };
        assert_eq!(out.len(), PEAK_BUCKETS);
        assert_eq!(out[0], 3);
    }
}
