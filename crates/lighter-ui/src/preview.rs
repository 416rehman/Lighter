//! Tile previews: the codec's own preview frame, kept as Rec. 709 luma in one
//! R8 atlas. Tiles are monochrome, so luma is all the slab needs (a quarter of RGBA memory);
//! the loupe decodes full colour on demand and never reads this atlas.
//!
//! Per preview the store keeps the luma pixels (to re-upload after atlas eviction and to
//! measure the adaptive veil for any crop) and the luma centroid (cover-fit anchor).

use std::collections::HashMap;

use crate::backend::{FileIndex, Preview};
use crate::layout::Rect;

/// Mild S-curve strength applied after the veil.
pub const S_CURVE: f32 = 0.35;
pub const VEIL_MIN: f32 = 0.38;
pub const VEIL_MAX: f32 = 0.62;
/// Target 95th-percentile luma after dimming the label band. Keeping it below the
/// muted text luma (0.49) preserves contrast against bright previews.
pub const LABEL_BAND_LUMA: f32 = 0.25;
/// Height of the label band measured for the veil, as a fraction of the tile.
const LABEL_BAND_FRACTION: f32 = 0.3;

/// Preview long edges the session may ask for.
pub const LADDER: [u32; 9] = [128, 192, 256, 384, 512, 768, 1024, 1536, 2048];
/// `Σ N·e² ≤ 8 Mi px` per session.
pub const SESSION_PIXELS: f64 = 8.0 * 1024.0 * 1024.0;
/// Atlas copies at ½ and ¼ exist while their long edge is at least this.
pub const MIN_LEVEL_EDGE: u32 = 32;
/// Levels kept per preview: e, ½, ¼.
pub const LEVELS: usize = 3;

/// Smallest ladder step ≥ `v` (the top step when none is).
pub fn ladder_ceil(v: f64) -> u32 {
    LADDER.iter().copied().find(|&e| f64::from(e) >= v).unwrap_or(LADDER[LADDER.len() - 1])
}

/// Largest ladder step ≤ `v` (the bottom step when none is).
pub fn ladder_floor(v: f64) -> u32 {
    LADDER.iter().rev().copied().find(|&e| f64::from(e) <= v).unwrap_or(LADDER[0])
}

/// The session's preview long edge `e` for `n` files on a monitor whose work area is
/// `work_px` device pixels, or `None` above 100 files (no previews):
///
/// ```text
/// T_L    = longest tile edge of the layout for N on the work area (N = 1: its long side)
/// need   = 1.5·T_L;  budget = min(2048, sqrt(8 Mi / N))
/// e      = min(ladder_ceil(need), ladder_floor(budget))
/// ```
///
/// The window never enters: resizing, maximizing or a DPI change never changes `e`.
pub fn preview_edge(n: u64, work_px: (u32, u32)) -> Option<u32> {
    if n == 0 || n > crate::layout::PER_FILE_MAX {
        return None;
    }
    let (w, h) = (f64::from(work_px.0.max(1)), f64::from(work_px.1.max(1)));
    let longest = if n == 1 {
        w.max(h)
    } else {
        let o = crate::layout::Orientation::next(None, w, h);
        match crate::layout::solve_grid(n as u32, w, h, o, None, false) {
            Some(g) => g.longest_edge(w, h),
            None => w.min(h),
        }
    };
    let need = 1.5 * longest;
    let budget = 2048.0f64.min((SESSION_PIXELS / n as f64).sqrt());
    Some(ladder_ceil(need).min(ladder_floor(budget)))
}

#[derive(Clone, Debug)]
pub struct LumaImage {
    pub width: u32,
    pub height: u32,
    pub luma: Vec<u8>,
    /// Luma-weighted centre of mass in pixels.
    pub centroid: (f32, f32),
}

impl LumaImage {
    /// Box-filters `preview` to at most `long_edge` and converts to Rec. 709 luma.
    pub fn from_preview(preview: &Preview, long_edge: u32) -> Option<LumaImage> {
        let (sw, sh) = (preview.width, preview.height);
        if sw == 0 || sh == 0 || preview.rgba.len() < (sw * sh * 4) as usize {
            return None;
        }
        let f = (long_edge as f32 / sw.max(sh) as f32).min(1.0);
        let w = ((sw as f32 * f).round() as u32).max(1);
        let h = ((sh as f32 * f).round() as u32).max(1);
        let mut luma = vec![0u8; (w * h) as usize];
        let (mut cx, mut cy, mut total) = (0.0f64, 0.0f64, 0.0f64);
        for y in 0..h {
            let y0 = (y * sh / h) as usize;
            let y1 = (((y + 1) * sh).div_ceil(h) as usize).clamp(y0 + 1, sh as usize);
            for x in 0..w {
                let x0 = (x * sw / w) as usize;
                let x1 = (((x + 1) * sw).div_ceil(w) as usize).clamp(x0 + 1, sw as usize);
                let mut acc = 0.0f32;
                for sy in y0..y1 {
                    let row = sy * sw as usize * 4;
                    for sx in x0..x1 {
                        let p = &preview.rgba[row + sx * 4..row + sx * 4 + 4];
                        let a = p[3] as f32 / 255.0;
                        acc += (0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32) * a;
                    }
                }
                let l = acc / ((y1 - y0) * (x1 - x0)) as f32;
                luma[(y * w + x) as usize] = l.round().clamp(0.0, 255.0) as u8;
                let wgt = f64::from(l);
                cx += wgt * (f64::from(x) + 0.5);
                cy += wgt * (f64::from(y) + 0.5);
                total += wgt;
            }
        }
        let centroid =
            if total > 0.0 { ((cx / total) as f32, (cy / total) as f32) } else { (w as f32 * 0.5, h as f32 * 0.5) };
        Some(LumaImage { width: w, height: h, luma, centroid })
    }

    /// Box-filtered copy at most `long_edge` on its long side (itself when already that small).
    pub fn downscaled(&self, long_edge: u32) -> LumaImage {
        let (sw, sh) = (self.width, self.height);
        let f = (long_edge as f32 / sw.max(sh).max(1) as f32).min(1.0);
        if f >= 1.0 {
            return self.clone();
        }
        let w = ((sw as f32 * f).round() as u32).max(1);
        let h = ((sh as f32 * f).round() as u32).max(1);
        let mut luma = vec![0u8; (w * h) as usize];
        for y in 0..h {
            let y0 = y * sh / h;
            let y1 = ((y + 1) * sh).div_ceil(h).clamp(y0 + 1, sh);
            for x in 0..w {
                let x0 = x * sw / w;
                let x1 = ((x + 1) * sw).div_ceil(w).clamp(x0 + 1, sw);
                let mut acc = 0u32;
                for sy in y0..y1 {
                    for sx in x0..x1 {
                        acc += u32::from(self.luma[(sy * sw + sx) as usize]);
                    }
                }
                let n = (y1 - y0) * (x1 - x0);
                luma[(y * w + x) as usize] = ((acc + n / 2) / n) as u8;
            }
        }
        let k = (w as f32 / sw as f32, h as f32 / sh as f32);
        LumaImage { width: w, height: h, luma, centroid: (self.centroid.0 * k.0, self.centroid.1 * k.1) }
    }

    /// The 2 × 2 box-filtered half-size copy (odd edges average what they have).
    pub fn half(&self) -> LumaImage {
        let (w, h) = (self.width.div_ceil(2).max(1), self.height.div_ceil(2).max(1));
        let mut luma = vec![0u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let (mut acc, mut n) = (0u32, 0u32);
                for sy in (y * 2)..((y * 2 + 2).min(self.height)) {
                    for sx in (x * 2)..((x * 2 + 2).min(self.width)) {
                        acc += u32::from(self.luma[(sy * self.width + sx) as usize]);
                        n += 1;
                    }
                }
                luma[(y * w + x) as usize] = ((acc + n / 2) / n.max(1)) as u8;
            }
        }
        LumaImage { width: w, height: h, luma, centroid: (self.centroid.0 * 0.5, self.centroid.1 * 0.5) }
    }

    /// Cover-fit crop for a tile of aspect `tile_aspect` (w/h), centred on the luma centroid and
    /// clamped inside the image. Returns x0, y0, x1, y1 in image pixels.
    pub fn cover_crop(&self, tile_aspect: f32) -> [f32; 4] {
        let (w, h) = (self.width as f32, self.height as f32);
        let aspect = w / h;
        if tile_aspect <= 0.0 || !tile_aspect.is_finite() {
            return [0.0, 0.0, w, h];
        }
        if aspect > tile_aspect {
            let cw = h * tile_aspect;
            let x0 = (self.centroid.0 - cw * 0.5).clamp(0.0, w - cw);
            [x0, 0.0, x0 + cw, h]
        } else {
            let ch = w / tile_aspect;
            let y0 = (self.centroid.1 - ch * 0.5).clamp(0.0, h - ch);
            [0.0, y0, w, y0 + ch]
        }
    }

    /// Veil alpha so the 95th-percentile luma under the label band of `crop` is at most
    /// [`LABEL_BAND_LUMA`] after the veil (clamped to 0.38-0.62).
    pub fn adaptive_veil(&self, crop: [f32; 4]) -> f32 {
        let band_top = crop[3] - (crop[3] - crop[1]) * LABEL_BAND_FRACTION;
        let (x0, x1) = (crop[0].max(0.0) as u32, (crop[2] as u32).min(self.width));
        let (y0, y1) = (band_top.max(0.0) as u32, (crop[3] as u32).min(self.height));
        if x1 <= x0 || y1 <= y0 {
            return VEIL_MIN;
        }
        let area = (x1 - x0) * (y1 - y0);
        let step = ((area as f32 / 4096.0).sqrt().ceil() as u32).max(1);
        let mut hist = [0u32; 256];
        let mut n = 0u32;
        for y in (y0..y1).step_by(step as usize) {
            for x in (x0..x1).step_by(step as usize) {
                hist[self.luma[(y * self.width + x) as usize] as usize] += 1;
                n += 1;
            }
        }
        let target = (n as f32 * 0.95).ceil() as u32;
        let mut acc = 0;
        let mut p95 = 255;
        for (v, &c) in hist.iter().enumerate() {
            acc += c;
            if acc >= target {
                p95 = v;
                break;
            }
        }
        let l = s_curve(p95 as f32 / 255.0);
        if l <= 0.0 {
            return VEIL_MIN;
        }
        (1.0 - LABEL_BAND_LUMA / l).clamp(VEIL_MIN, VEIL_MAX)
    }
}

/// The shader's tone curve, mirrored for the veil measurement.
pub fn s_curve(v: f32) -> f32 {
    let s = v * v * (3.0 - 2.0 * v);
    v + (s - v) * S_CURVE
}

/// Pixels to copy into the preview atlas.
#[derive(Clone, Debug)]
pub struct PreviewUpload {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

#[derive(Debug)]
struct Entry {
    /// Level 0 (at most `e` on the long edge), then the ½ and ¼ copies that are ≥ 32 px.
    levels: Vec<LumaImage>,
    /// Top-left of each level in the atlas while resident.
    slots: Vec<Option<(u32, u32)>>,
}

/// Level 0 plus its ½ and ¼ copies while they are at least [`MIN_LEVEL_EDGE`] long.
fn levels_of(image: LumaImage) -> Vec<LumaImage> {
    let mut levels = vec![image];
    while levels.len() < LEVELS {
        let half = levels[levels.len() - 1].half();
        if half.width.max(half.height) < MIN_LEVEL_EDGE {
            break;
        }
        levels.push(half);
    }
    levels
}

/// Where a resident preview's levels sit in the atlas: x, y, w, h per level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Resident {
    pub levels: [[f32; 4]; LEVELS],
    pub count: usize,
}

impl Resident {
    /// The level with at most 2 texels per pixel when level 0 has `texels_per_px` (the
    /// coarsest copy when even it has more), and the factor from level-0 to that level's pixels.
    pub fn level_for(&self, texels_per_px: f32) -> (usize, [f32; 2]) {
        let mut level = 0;
        while level + 1 < self.count && texels_per_px / (1u32 << level) as f32 > 2.0 {
            level += 1;
        }
        let base = self.levels[0];
        let l = self.levels[level];
        (level, [l[2] / base[2].max(1.0), l[3] / base[3].max(1.0)])
    }

    /// Crop (level-0 pixels) mapped into the atlas at the level fitting `texels_per_px`.
    pub fn uv(&self, crop: [f32; 4], texels_per_px: f32) -> [f32; 4] {
        let (level, [fx, fy]) = self.level_for(texels_per_px);
        let l = self.levels[level];
        atlas_uv([l[0], l[1], l[2], l[3]], [crop[0] * fx, crop[1] * fy, crop[2] * fx, crop[3] * fy])
    }
}

/// Previews by file plus their atlas residency.
#[derive(Debug)]
pub struct PreviewStore {
    entries: HashMap<FileIndex, Entry>,
    size: u32,
    shelves: Vec<(u32, u32, u32)>,
    next_y: u32,
    uploads: Vec<PreviewUpload>,
    overflowed: bool,
    /// Set when an overflow emptied the atlas, cleared by a frame that fits: a second overflow
    /// while refilling means the visible previews cannot fit at all.
    refilling: bool,
    /// The session's `e`; only shrinks until [`PreviewStore::clear`].
    long_edge: Option<u32>,
}

impl PreviewStore {
    pub fn new(atlas_size: u32) -> PreviewStore {
        PreviewStore {
            entries: HashMap::new(),
            size: atlas_size,
            shelves: Vec::new(),
            next_y: 0,
            uploads: Vec::new(),
            overflowed: false,
            refilling: false,
            long_edge: None,
        }
    }

    pub fn atlas_size(&self) -> u32 {
        self.size
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, file: FileIndex) -> bool {
        self.entries.contains_key(&file)
    }

    /// Level 0 of `file`'s preview.
    pub fn get(&self, file: FileIndex) -> Option<&LumaImage> {
        self.entries.get(&file).and_then(|e| e.levels.first())
    }

    /// Lowers the session's long edge to `e` (N grew); it never rises within a session.
    /// Previews stored larger are box-filtered down so `Σ N·e²` stays in budget. Returns true
    /// when it changed.
    pub fn shrink_long_edge(&mut self, e: u32) -> bool {
        let next = self.long_edge.map_or(e, |cur| cur.min(e));
        let changed = self.long_edge != Some(next);
        self.long_edge = Some(next);
        if changed {
            let limit = self.long_edge();
            let mut moved = false;
            for entry in self.entries.values_mut() {
                let top = &entry.levels[0];
                if top.width.max(top.height) > limit {
                    entry.levels = levels_of(top.downscaled(limit));
                    entry.slots = vec![None; entry.levels.len()];
                    moved = true;
                }
            }
            if moved {
                // Stale slots are reclaimed by starting the shelves afresh.
                self.evict_all();
            }
        }
        changed
    }

    /// Long edge for new inserts: the session's `e`, never more than half the atlas so a
    /// preview and its copies always fit.
    pub fn long_edge(&self) -> u32 {
        self.long_edge.unwrap_or(LADDER[2]).min(self.size / 2)
    }

    /// Stores `preview` box-filtered to the session's long edge, plus its ½ and ¼ copies.
    pub fn insert(&mut self, file: FileIndex, preview: &Preview) {
        let Some(image) = LumaImage::from_preview(preview, self.long_edge()) else { return };
        let levels = levels_of(image);
        let slots = vec![None; levels.len()];
        self.entries.insert(file, Entry { levels, slots });
    }

    pub fn remove(&mut self, file: FileIndex) {
        self.entries.remove(&file);
    }

    /// Drops every preview and starts a new session (its `e` is sized afresh).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.evict_all();
        self.uploads.clear();
        self.refilling = false;
        self.long_edge = None;
    }

    /// Forgets every atlas position (the GPU texture was recreated); previews re-upload on use.
    pub fn reset_residency(&mut self) {
        self.evict_all();
        self.uploads.clear();
    }

    fn evict_all(&mut self) {
        self.shelves.clear();
        self.next_y = 0;
        for e in self.entries.values_mut() {
            e.slots.iter_mut().for_each(|s| *s = None);
        }
    }

    fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        let (w, h) = (w + 2, h + 2);
        if w > self.size || h > self.size {
            return None;
        }
        for shelf in &mut self.shelves {
            if shelf.1 >= h && shelf.2 + w <= self.size {
                let x = shelf.2;
                shelf.2 += w;
                return Some((x + 1, shelf.0 + 1));
            }
        }
        if self.next_y + h > self.size {
            return None;
        }
        let y = self.next_y;
        self.next_y += h;
        self.shelves.push((y, h, w));
        Some((1, y + 1))
    }

    /// Atlas positions of `file`'s preview levels, uploading what is missing. When the atlas is
    /// full everything is evicted and [`PreviewStore::take_overflow`] reports it, so the frame
    /// is rebuilt with fresh positions.
    pub fn resident(&mut self, file: FileIndex) -> Option<Resident> {
        let count = self.entries.get(&file)?.levels.len();
        let mut out = Resident { levels: [[0.0; 4]; LEVELS], count };
        for level in 0..count {
            let (w, h, slot) = {
                let e = self.entries.get(&file)?;
                (e.levels[level].width, e.levels[level].height, e.slots[level])
            };
            let (x, y) = match slot {
                Some(s) => s,
                None => {
                    let pos = match self.alloc(w, h) {
                        Some(p) => p,
                        None => {
                            if self.refilling {
                                // Refilled from empty and still full: the visible previews do
                                // not fit this atlas at `e`, so `e` takes the next ladder step
                                // down (it only shrinks) instead of thrashing every frame.
                                let e = ladder_floor(f64::from(self.long_edge()) - 1.0);
                                self.shrink_long_edge(e);
                            }
                            // Every position is void now: the frame is rebuilt and re-uploads.
                            self.evict_all();
                            self.uploads.clear();
                            self.overflowed = true;
                            self.refilling = true;
                            return None;
                        }
                    };
                    let e = self.entries.get_mut(&file)?;
                    e.slots[level] = Some(pos);
                    self.uploads.push(PreviewUpload { x: pos.0, y: pos.1, w, h, data: e.levels[level].luma.clone() });
                    pos
                }
            };
            out.levels[level] = [x as f32, y as f32, w as f32, h as f32];
        }
        Some(out)
    }

    /// Whether the atlas overflowed since the last call (the frame must be rebuilt).
    pub fn take_overflow(&mut self) -> bool {
        let overflowed = std::mem::take(&mut self.overflowed);
        if !overflowed {
            self.refilling = false;
        }
        overflowed
    }

    pub fn take_uploads(&mut self) -> Vec<PreviewUpload> {
        std::mem::take(&mut self.uploads)
    }
}

/// Crop rectangle mapped into atlas pixels.
pub fn atlas_uv(atlas: [f32; 4], crop: [f32; 4]) -> [f32; 4] {
    // Half-texel inset keeps bilinear taps inside the preview.
    [atlas[0] + crop[0] + 0.5, atlas[1] + crop[1] + 0.5, atlas[0] + crop[2] - 0.5, atlas[1] + crop[3] - 0.5]
}

/// Aspect of a tile rect, guarding degenerate sizes during morphs.
pub fn aspect(r: Rect) -> f32 {
    if r.h <= 0.0 { 1.0 } else { (r.w / r.h).max(0.01) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn gradient(w: u32, h: u32, bright_right: bool) -> Preview {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                let v = if bright_right { (x * 255 / (w - 1)) as u8 } else { 128 };
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        Preview { width: w, height: h, rgba: Arc::from(rgba) }
    }

    #[test]
    fn downsample_keeps_aspect_and_luma() {
        let img = LumaImage::from_preview(&gradient(800, 400, false), 256).unwrap();
        assert_eq!((img.width, img.height), (256, 128));
        assert!(img.luma.iter().all(|&l| l == 128));
        assert!((img.centroid.0 - 128.0).abs() < 0.5);
    }

    #[test]
    fn cover_crop_follows_the_luma_centroid() {
        let img = LumaImage::from_preview(&gradient(400, 100, true), 400).unwrap();
        assert!(img.centroid.0 > 250.0);
        let c = img.cover_crop(0.5);
        assert!((c[2] - c[0] - 50.0).abs() < 1e-3);
        assert!(c[0] > 200.0 && c[2] <= 400.0);
        let wide = img.cover_crop(8.0);
        assert_eq!(wide[0], 0.0);
        assert!((wide[3] - wide[1] - 50.0).abs() < 1e-3);
    }

    #[test]
    fn veil_brings_bright_label_band_under_limit() {
        let white = LumaImage { width: 10, height: 10, luma: vec![255; 100], centroid: (5.0, 5.0) };
        assert_eq!(white.adaptive_veil([0.0, 0.0, 10.0, 10.0]), VEIL_MAX, "the veil never exceeds its token");
        let mid = LumaImage { width: 10, height: 10, luma: vec![110; 100], centroid: (5.0, 5.0) };
        let v = mid.adaptive_veil([0.0, 0.0, 10.0, 10.0]);
        assert!(v > VEIL_MIN && v < VEIL_MAX, "veil {v}");
        assert!((s_curve(110.0 / 255.0) * (1.0 - v) - LABEL_BAND_LUMA).abs() < 1e-4);
        let dark = LumaImage { width: 10, height: 10, luma: vec![20; 100], centroid: (5.0, 5.0) };
        assert_eq!(dark.adaptive_veil([0.0, 0.0, 10.0, 10.0]), VEIL_MIN);
    }

    #[test]
    fn atlas_evicts_when_full_and_reports_overflow() {
        let mut store = PreviewStore::new(600);
        store.shrink_long_edge(256);
        for i in 0..3 {
            store.insert(i, &gradient(256, 256, false));
        }
        assert!(store.resident(0).is_some());
        assert!(!store.take_overflow());
        assert!(store.resident(1).is_some());
        assert_eq!(store.take_uploads().len(), 6, "e, ½ and ¼ of each");
        assert!(store.resident(2).is_none());
        assert!(store.take_overflow());
        assert!(store.resident(2).is_some());
        assert!(store.take_uploads().len() == 3);
        assert!(store.resident(2).is_some());
        assert!(store.take_uploads().is_empty());
    }

    #[test]
    fn a_working_set_larger_than_the_atlas_lowers_e_instead_of_thrashing() {
        let mut store = PreviewStore::new(1024);
        store.shrink_long_edge(512);
        for i in 0..12 {
            store.insert(i, &gradient(512, 512, false));
        }
        // Frames as `Ui::build` runs them: every tile asks for its preview, and an overflow
        // rebuilds the frame once.
        let mut frame = || {
            for _ in 0..2 {
                for i in 0..12 {
                    store.resident(i);
                }
                if !store.take_overflow() {
                    return true;
                }
            }
            false
        };
        let settled = (0..4).position(|_| frame()).expect("the working set fits after a few frames");
        assert!(settled <= 2, "fits within {settled} frames");
        assert_eq!(store.long_edge(), 192, "512 → 384 → 256 → 192 until twelve fit with their copies");
        let _ = store.take_uploads();
        for _ in 0..3 {
            for i in 0..12 {
                assert!(store.resident(i).is_some());
            }
            assert!(!store.take_overflow());
            assert!(store.take_uploads().is_empty(), "a steady frame uploads nothing");
        }
    }

    #[test]
    fn levels_halve_down_to_32() {
        let mut store = PreviewStore::new(4096);
        store.shrink_long_edge(128);
        store.insert(0, &gradient(300, 100, true));
        let r = store.resident(0).unwrap();
        assert_eq!(r.count, 3, "128 × 43, 64 × 22, 32 × 11");
        assert_eq!((r.levels[0][2], r.levels[0][3]), (128.0, 43.0));
        assert_eq!((r.levels[1][2], r.levels[1][3]), (64.0, 22.0));
        assert_eq!((r.levels[2][2], r.levels[2][3]), (32.0, 11.0));
        assert_eq!(r.level_for(1.0).0, 0);
        assert_eq!(r.level_for(2.0).0, 0);
        assert_eq!(r.level_for(3.0).0, 1);
        assert_eq!(r.level_for(9.0).0, 2, "the coarsest copy when even it has more");
        store.shrink_long_edge(64);
        store.insert(1, &gradient(300, 100, true));
        assert_eq!(store.resident(1).unwrap().count, 2, "64 × 21 and 32 × 11; 16 × 6 is too small");
        let img = LumaImage::from_preview(&gradient(9, 5, false), 64).unwrap();
        let half = img.half();
        assert_eq!((half.width, half.height), (5, 3));
        assert!(half.luma.iter().all(|&l| l == 128));
    }

    #[test]
    fn long_edge_only_shrinks_within_a_session() {
        let mut store = PreviewStore::new(4096);
        assert!(store.shrink_long_edge(1536));
        assert!(!store.shrink_long_edge(2048));
        assert_eq!(store.long_edge(), 1536);
        assert!(store.shrink_long_edge(512));
        assert_eq!(store.long_edge(), 512);
        store.clear();
        store.shrink_long_edge(2048);
        assert_eq!(store.long_edge(), 2048);
        store.insert(0, &gradient(4000, 2000, false));
        assert_eq!(store.get(0).map(|i| (i.width, i.height)), Some((2048, 1024)));
        store.shrink_long_edge(512);
        assert_eq!(store.get(0).map(|i| (i.width, i.height)), Some((512, 256)), "stored previews follow e down");
        assert!(store.resident(0).is_some());
        let mut small = PreviewStore::new(2048);
        small.shrink_long_edge(2048);
        assert_eq!(small.long_edge(), 1024, "a preview and its copies always fit the atlas");
    }

    #[test]
    fn preview_edges_match_the_design_table() {
        let rows: [((u32, u32), [u32; 8]); 6] = [
            ((1366, 720), [2048, 1536, 1536, 1024, 768, 384, 384, 192]),
            ((1280, 752), [2048, 1536, 1536, 1024, 768, 384, 384, 192]),
            ((1920, 1032), [2048, 2048, 1536, 1024, 768, 512, 384, 256]),
            ((3840, 2112), [2048, 2048, 1536, 1024, 768, 512, 384, 256]),
            ((1080, 1872), [2048, 2048, 1536, 1024, 768, 512, 384, 256]),
            ((7680, 4272), [2048, 2048, 1536, 1024, 768, 512, 384, 256]),
        ];
        for (work, expect) in rows {
            for (i, n) in [1u64, 2, 3, 5, 10, 24, 50, 100].into_iter().enumerate() {
                assert_eq!(preview_edge(n, work), Some(expect[i]), "work {work:?} n {n}");
            }
        }
        assert_eq!(preview_edge(101, (1920, 1032)), None);
        assert_eq!(preview_edge(0, (1920, 1032)), None);
        assert_eq!(ladder_ceil(5000.0), 2048);
        assert_eq!(ladder_floor(10.0), 128);
    }
}
