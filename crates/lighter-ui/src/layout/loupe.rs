//! The split loupe at any window shape: cover or contain fit, zoom about a point,
//! the divider's span and gaps, and the label forms.

use super::Rect;
use super::labels::{INSET, LABEL_HYSTERESIS};

/// Cover becomes contain-fit when it would keep less than this share of the image.
pub const COVER_MIN_KEPT: f64 = 0.5;
pub const ZOOM_MAX: f64 = 8.0;
/// Gap between the left and right label blocks of the inline form, and of the two-line form.
pub const INLINE_GAP: f64 = 45.0;
pub const STACKED_GAP: f64 = 30.0;
/// The divider breaks this far around a label line box it crosses.
pub const LABEL_CLEARANCE: f64 = 3.0;
/// Radius of the divider node's ring; the divider stops at it.
pub const NODE_RADIUS: f64 = 6.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fit {
    Cover,
    Contain,
}

/// Share of the image cover-fit keeps in the slab: `min(a_i, a_s) / max(a_i, a_s)`.
pub fn cover_kept(image: (f64, f64), slab: (f64, f64)) -> f64 {
    let ai = image.0.max(1.0) / image.1.max(1.0);
    let a_s = slab.0.max(1.0) / slab.1.max(1.0);
    ai.min(a_s) / ai.max(a_s)
}

/// Cover unless it would keep less than half the image (aspects more than 2× apart).
pub fn loupe_fit(image: (f64, f64), slab: (f64, f64)) -> Fit {
    if cover_kept(image, slab) < COVER_MIN_KEPT { Fit::Contain } else { Fit::Cover }
}

/// Where the image lies in `slab` at `zoom` (1-8) about `anchor` (slab coordinates): the fit
/// rect, scaled about the anchor and clamped so the image never leaves an edge it covered.
pub fn image_rect(image: (f64, f64), slab: Rect, fit: Fit, zoom: f64, anchor: (f64, f64)) -> Rect {
    let (iw, ih) = (image.0.max(1.0), image.1.max(1.0));
    let (sw, sh) = (f64::from(slab.w).max(1.0), f64::from(slab.h).max(1.0));
    let base = match fit {
        Fit::Cover => (sw / iw).max(sh / ih),
        Fit::Contain => (sw / iw).min(sh / ih),
    };
    let zoom = zoom.clamp(1.0, ZOOM_MAX);
    let (w, h) = (iw * base, ih * base);
    let (x0, y0) = (f64::from(slab.x) + (sw - w) / 2.0, f64::from(slab.y) + (sh - h) / 2.0);
    // Scale about the anchor, then keep the slab covered on each axis the image spans.
    let (zw, zh) = (w * zoom, h * zoom);
    let mut x = anchor.0 - (anchor.0 - x0) * zoom;
    let mut y = anchor.1 - (anchor.1 - y0) * zoom;
    let clamp_axis = |pos: &mut f64, len: f64, start: f64, extent: f64| {
        if len >= extent {
            *pos = pos.min(start).max(start + extent - len);
        } else {
            *pos = start + (extent - len) / 2.0;
        }
    };
    clamp_axis(&mut x, zw, f64::from(slab.x), sw);
    clamp_axis(&mut y, zh, f64::from(slab.y), sh);
    Rect::new(x as f32, y as f32, zw as f32, zh as f32)
}

/// The divider: x clamped to the image's visible x-range, spanning its visible height, with the
/// node at the centre of that span.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Divider {
    pub x: f32,
    pub top: f32,
    pub bottom: f32,
    pub node_y: f32,
}

pub fn divider(image: Rect, slab: Rect, pointer_x: f32) -> Divider {
    let visible = image.intersection(slab);
    let x = pointer_x.clamp(visible.x, visible.right().max(visible.x));
    let (top, bottom) = (visible.y, visible.bottom());
    Divider { x, top, bottom, node_y: (top + bottom) * 0.5 }
}

/// The drawn pieces of the divider: its span minus the node ring and the line boxes (± 3 px) of
/// at most two labels it crosses.
pub fn divider_segments(d: &Divider, node: bool, boxes: &[Rect]) -> Vec<(f32, f32)> {
    let mut gaps: Vec<(f32, f32)> = boxes
        .iter()
        .filter(|b| d.x >= b.x && d.x <= b.right())
        .take(2)
        .map(|b| (b.y - LABEL_CLEARANCE as f32, b.bottom() + LABEL_CLEARANCE as f32))
        .collect();
    if node {
        let r = NODE_RADIUS as f32;
        gaps.push((d.node_y - r, d.node_y + r));
    }
    gaps.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out = Vec::new();
    let mut y = d.top;
    for (g0, g1) in gaps {
        if g0 > y {
            out.push((y, g0.min(d.bottom)));
        }
        y = y.max(g1);
        if y >= d.bottom {
            break;
        }
    }
    if y < d.bottom {
        out.push((y, d.bottom));
    }
    out.retain(|(a, b)| b > a);
    out
}

/// Loupe label forms, roomiest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LoupeLabelForm {
    /// `ORIGINAL  18.4 MB` … `LIGHTER  2.1 MB  −88%  SSIM 94` on one line (render 13).
    Inline = 0,
    /// Two lines per side.
    TwoLines = 1,
    /// Right side in three lines: `LIGHTER` / `2.1 MB  −88%` / `SSIM 94`.
    ThreeLines = 2,
}

/// Measured widths of the loupe labels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoupeLabelWidths {
    /// Left block inline (`ORIGINAL  18.4 MB`).
    pub left: f64,
    /// Right block inline.
    pub right: f64,
    /// Widest left line of the two-line form.
    pub left_line: f64,
    /// Widest right line of the two-line form (`2.1 MB  −88%  SSIM 94`).
    pub right_line: f64,
}

/// First form that fits `w`: inline when `20 + wL + 45 + wR + 20 ≤ W`, two lines when
/// `20 + wL2 + 30 + wR2 + 20 ≤ W`, else three. A roomier form than `current` needs 8 px spare.
pub fn loupe_label_form(w: f64, m: &LoupeLabelWidths, current: Option<LoupeLabelForm>) -> LoupeLabelForm {
    let spare = |f: LoupeLabelForm| if current.is_some_and(|c| f < c) { LABEL_HYSTERESIS } else { 0.0 };
    if 2.0 * INSET + m.left + INLINE_GAP + m.right <= w - spare(LoupeLabelForm::Inline) {
        LoupeLabelForm::Inline
    } else if 2.0 * INSET + m.left_line + STACKED_GAP + m.right_line <= w - spare(LoupeLabelForm::TwoLines) {
        LoupeLabelForm::TwoLines
    } else {
        LoupeLabelForm::ThreeLines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLAB: Rect = Rect::new(0.0, 0.0, 920.0, 336.0);

    #[test]
    fn fit_switches_past_twice_the_aspect() {
        assert_eq!(loupe_fit((3000.0, 2000.0), (920.0, 336.0)), Fit::Cover);
        assert!((cover_kept((3000.0, 2000.0), (920.0, 336.0)) - 0.5478).abs() < 1e-3);
        assert_eq!(loupe_fit((2000.0, 3000.0), (920.0, 336.0)), Fit::Contain, "portrait image, landscape slab");
        assert_eq!(loupe_fit((6000.0, 1000.0), (360.0, 640.0)), Fit::Contain, "panorama in a portrait window");
        assert_eq!(loupe_fit((1000.0, 1000.0), (600.0, 600.0)), Fit::Cover);
    }

    #[test]
    fn image_rects_cover_or_contain() {
        let r = image_rect((3000.0, 2000.0), SLAB, Fit::Cover, 1.0, (460.0, 168.0));
        assert!((r.w - 920.0).abs() < 1e-9 && r.x.abs() < 1e-9);
        assert!((r.h - 613.333).abs() < 0.01 && r.y < 0.0);
        let c = image_rect((2000.0, 3000.0), SLAB, Fit::Contain, 1.0, (460.0, 168.0));
        assert_eq!((c.h, c.y), (336.0, 0.0));
        assert_eq!((c.w, c.x), (224.0, 348.0));
        // Zoom about the pointer keeps the point under it and the slab covered.
        let z = image_rect((3000.0, 2000.0), SLAB, Fit::Cover, 2.0, (100.0, 100.0));
        assert_eq!((z.w, z.x), (1840.0, -100.0));
        let z = image_rect((3000.0, 2000.0), SLAB, Fit::Cover, 2.0, (460.0, 168.0));
        assert_eq!(z.x, -460.0);
    }

    #[test]
    fn divider_stays_on_the_image() {
        let c = image_rect((2000.0, 3000.0), SLAB, Fit::Contain, 1.0, (460.0, 168.0));
        let d = divider(c, SLAB, 10.0);
        assert_eq!((d.x, d.top, d.bottom, d.node_y), (348.0, 0.0, 336.0, 168.0));
        let wide = image_rect((6000.0, 1000.0), Rect::new(0.0, 0.0, 360.0, 640.0), Fit::Contain, 1.0, (180.0, 320.0));
        let d = divider(wide, Rect::new(0.0, 0.0, 360.0, 640.0), 500.0);
        assert_eq!(d.x, 360.0);
        assert_eq!((d.top, d.bottom), (290.0, 350.0), "the divider spans only the image");
        let segs = divider_segments(&d, true, &[]);
        assert_eq!(segs, vec![(290.0, 314.0), (326.0, 350.0)]);
    }

    #[test]
    fn divider_breaks_around_labels() {
        let d = Divider { x: 400.0, top: 0.0, bottom: 336.0, node_y: 168.0 };
        let boxes = [Rect::new(380.0, 300.0, 100.0, 19.0), Rect::new(500.0, 280.0, 50.0, 19.0)];
        let segs = divider_segments(&d, true, &boxes);
        assert_eq!(segs, vec![(0.0, 162.0), (174.0, 297.0), (322.0, 336.0)]);
    }

    #[test]
    fn label_forms_follow_width() {
        let m = LoupeLabelWidths { left: 160.0, right: 280.0, left_line: 80.0, right_line: 190.0 };
        assert_eq!(loupe_label_form(920.0, &m, None), LoupeLabelForm::Inline);
        assert_eq!(loupe_label_form(525.0, &m, None), LoupeLabelForm::Inline);
        assert_eq!(loupe_label_form(524.0, &m, None), LoupeLabelForm::TwoLines);
        assert_eq!(loupe_label_form(340.0, &m, None), LoupeLabelForm::TwoLines);
        assert_eq!(loupe_label_form(339.0, &m, None), LoupeLabelForm::ThreeLines);
        assert_eq!(loupe_label_form(530.0, &m, Some(LoupeLabelForm::TwoLines)), LoupeLabelForm::TwoLines);
        assert_eq!(loupe_label_form(533.0, &m, Some(LoupeLabelForm::TwoLines)), LoupeLabelForm::Inline);
    }
}
