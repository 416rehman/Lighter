//! File layout in device pixels, independent of GPU rendering.
//!
//! Everything here is deterministic in `(slab px, scale, text scale, N, groups)` plus the small
//! [`LayoutMemory`] that carries hysteresis, so hit-testing is O(1) arithmetic and the headless
//! tests can assert exact rectangles. Geometry that the web mirror shares (`js/layout.js`) is
//! computed in `f64` and integer device pixels with the same expressions as the JavaScript port;
//! `tests/layout_tables.rs` writes the shared fixtures that prove both agree.
//!
//! - [`grid`]: orientation, the balanced-row tile solver, tile edges, hit testing, neighbours.
//! - [`mosaic`]: fill order, mosaic geometry and group bands along either axis.
//! - [`labels`]: title size, field radii, halftone pitch, text sizes, label forms, chrome zones.
//! - [`compartment`]: window modes, compartment presentation, heights and rungs.
//! - [`loupe`]: cover/contain fit, divider span and label forms of the split loupe.

pub mod compartment;
pub mod grid;
pub mod labels;
pub mod loupe;
pub mod mosaic;

pub use grid::{
    Arrangement, GridSpec, LayoutMemory, NavDir, Orientation, resolve, smallest_tile, solve_grid, tile_at,
    tile_rects_px,
};
pub use mosaic::{
    AGGREGATE_PITCH, Band, BandInput, FillOrder, MIN_PITCH, MosaicGeometry, OTHER_GROUP, bands, mosaic_geometry,
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Point {
        Point { x, y }
    }

    pub fn distance(self, other: Point) -> f32 {
        ((self.x - other.x).powi(2) + (self.y - other.y).powi(2)).sqrt()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn from_array(a: [f32; 4]) -> Rect {
        Rect::new(a[0], a[1], a[2], a[3])
    }

    pub fn to_array(self) -> [f32; 4] {
        [self.x, self.y, self.w, self.h]
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn center(self) -> Point {
        Point::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    pub fn contains(self, p: Point) -> bool {
        p.x >= self.x && p.x < self.right() && p.y >= self.y && p.y < self.bottom()
    }

    pub fn inset(self, d: f32) -> Rect {
        Rect::new(self.x + d, self.y + d, (self.w - 2.0 * d).max(0.0), (self.h - 2.0 * d).max(0.0))
    }

    /// Grows the rect by `d` on every side.
    pub fn outset(self, d: f32) -> Rect {
        Rect::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }

    pub fn lerp(self, other: Rect, t: f32) -> Rect {
        let l = |a: f32, b: f32| a + (b - a) * t;
        Rect::new(l(self.x, other.x), l(self.y, other.y), l(self.w, other.w), l(self.h, other.h))
    }

    /// True when the two rects share interior area (touching edges do not count).
    pub fn intersects(self, other: Rect) -> bool {
        self.x < other.right() && other.x < self.right() && self.y < other.bottom() && other.y < self.bottom()
    }

    pub fn intersection(self, other: Rect) -> Rect {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    }

    pub fn union(self, other: Rect) -> Rect {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        Rect::new(x0, y0, self.right().max(other.right()) - x0, self.bottom().max(other.bottom()) - y0)
    }

    /// Edges rounded to the physical pixel grid so seams stay one device pixel wide.
    pub fn snapped(self, scale: f32) -> Rect {
        let s = |v: f32| (v * scale).round() / scale;
        let (x0, y0, x1, y1) = (s(self.x), s(self.y), s(self.right()), s(self.bottom()));
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    /// The device-pixel rect covering this rect at `scale` (edges rounded).
    pub fn to_px(self, scale: f32) -> PxRect {
        let x0 = (f64::from(self.x) * f64::from(scale)).round() as i32;
        let y0 = (f64::from(self.y) * f64::from(scale)).round() as i32;
        let x1 = (f64::from(self.right()) * f64::from(scale)).round() as i32;
        let y1 = (f64::from(self.bottom()) * f64::from(scale)).round() as i32;
        PxRect::new(x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }
}

/// A rectangle in whole device pixels. Every layout output is one of these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PxRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl PxRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> PxRect {
        PxRect { x, y, w, h }
    }

    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn area(self) -> i64 {
        i64::from(self.w.max(0)) * i64::from(self.h.max(0))
    }

    /// The same rect in logical pixels at `scale`.
    pub fn to_logical(self, scale: f32) -> Rect {
        let s = f64::from(scale.max(1e-3));
        Rect::new(
            (f64::from(self.x) / s) as f32,
            (f64::from(self.y) / s) as f32,
            (f64::from(self.w) / s) as f32,
            (f64::from(self.h) / s) as f32,
        )
    }

    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x) && x < f64::from(self.right()) && y >= f64::from(self.y) && y < f64::from(self.bottom())
    }
}

/// `floor(i·len/n + 0.5)`: the shared partition edge. Integer arithmetic,
/// so Rust and JavaScript (`Math.floor(i * len / n + 0.5)` in doubles) agree bit for bit.
pub fn partition_edge(i: u32, len: i32, n: u32) -> i32 {
    let n = i64::from(n.max(1));
    ((2 * i64::from(i) * i64::from(len) + n) / (2 * n)) as i32
}

/// Layout tier for the whole slab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
    Idle,
    Single,
    Dual,
    SingleRow,
    GridWrap,
    MicroMosaic,
    Grouped,
}

impl Tier {
    pub fn is_per_file(self) -> bool {
        matches!(self, Tier::Single | Tier::Dual | Tier::SingleRow | Tier::GridWrap)
    }

    pub fn is_mosaic(self) -> bool {
        matches!(self, Tier::MicroMosaic | Tier::Grouped)
    }
}

/// Last file count named SINGLE_ROW; the geometry comes from the solver.
pub const SINGLE_ROW_MAX: u64 = 10;
/// Above this the UI holds no per-file scene nodes and no previews.
pub const PER_FILE_MAX: u64 = 100;

/// Tier for `n` files spread over `groups` non-empty groups.
///
/// Groups share a tile layout up to 100 files. Larger batches use a mosaic without previews.
pub fn tier(n: u64, groups: usize) -> Tier {
    match n {
        0 => Tier::Idle,
        1 => Tier::Single,
        2 => Tier::Dual,
        3..=SINGLE_ROW_MAX => Tier::SingleRow,
        11..=PER_FILE_MAX => Tier::GridWrap,
        _ if groups >= 2 => Tier::Grouped,
        _ => Tier::MicroMosaic,
    }
}

/// Middle-truncates `text` with `…` so `measure(result) <= max_width`, keeping the tail (and so
/// the extension) visible: `studio_hero.png` → `studio_he…ro.png`.
pub fn truncate_middle(text: &str, max_width: f32, mut measure: impl FnMut(&str) -> f32) -> String {
    if measure(text) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let ext_len = text.rfind('.').map(|i| text[i..].chars().count()).unwrap_or(0);
    let build = |keep: usize| -> String {
        let tail = (ext_len + 2).max(keep * 2 / 5).min(keep);
        let head = keep - tail;
        let mut s: String = chars[..head].iter().collect();
        s.push('\u{2026}');
        s.extend(&chars[chars.len() - tail..]);
        s
    };
    // Largest `keep` whose rendering fits (monotone in `keep`).
    let (mut lo, mut hi) = (0usize, chars.len() - 1);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if measure(&build(mid)) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 && measure("\u{2026}") > max_width {
        return String::new();
    }
    build(lo)
}

/// The middle truncation of `text` keeping exactly `keep` characters plus `…` (label form 4
/// needs the width of a 10-character truncation before it truncates).
pub fn truncate_middle_chars(text: &str, keep: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if keep >= chars.len() {
        return text.to_owned();
    }
    let ext_len = text.rfind('.').map(|i| text[i..].chars().count()).unwrap_or(0);
    let tail = (ext_len + 2).max(keep * 2 / 5).min(keep);
    let head = keep - tail;
    let mut s: String = chars[..head].iter().collect();
    s.push('\u{2026}');
    s.extend(&chars[chars.len() - tail..]);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_follow_spec_table() {
        assert_eq!(tier(0, 0), Tier::Idle);
        assert_eq!(tier(1, 1), Tier::Single);
        assert_eq!(tier(2, 2), Tier::Dual);
        assert_eq!(tier(3, 1), Tier::SingleRow);
        assert_eq!(tier(10, 2), Tier::SingleRow);
        assert_eq!(tier(11, 1), Tier::GridWrap);
        assert_eq!(tier(100, 3), Tier::GridWrap);
        assert_eq!(tier(101, 1), Tier::MicroMosaic);
        assert_eq!(tier(600, 2), Tier::Grouped);
        assert_eq!(tier(1_000_000, 1), Tier::MicroMosaic);
    }

    #[test]
    fn partition_edges_match_the_float_expression() {
        for len in [1, 7, 199, 336, 920, 1381, 4320] {
            for n in 1..=40u32 {
                for i in 0..=n {
                    let f = (f64::from(i) * f64::from(len) / f64::from(n) + 0.5).floor() as i32;
                    assert_eq!(partition_edge(i, len, n), f, "i {i} len {len} n {n}");
                }
            }
        }
    }

    #[test]
    fn px_rects_round_trip() {
        let r = Rect::new(10.0, 20.0, 100.4, 50.6);
        let p = r.to_px(1.5);
        assert_eq!(p, PxRect::new(15, 30, 151, 76));
        assert!(r.intersects(Rect::new(100.0, 60.0, 50.0, 50.0)));
        assert!(!r.intersects(Rect::new(110.4, 20.0, 5.0, 5.0)));
    }

    fn mono(s: &str) -> f32 {
        s.chars().count() as f32 * 10.0
    }

    #[test]
    fn middle_truncation_keeps_extension() {
        assert_eq!(truncate_middle("hero_a.png", 200.0, mono), "hero_a.png");
        assert_eq!(truncate_middle("studio_hero.png", 150.0, mono), "studio_hero.png");
        let t = truncate_middle("studio_hero.png", 120.0, mono);
        assert_eq!(t, "studi\u{2026}ro.png");
        let t = truncate_middle("studio_hero_final_v2.png", 160.0, mono);
        assert!(mono(&t) <= 160.0);
        assert!(t.ends_with(".png"), "{t}");
        assert!(t.contains('\u{2026}'));
        assert!(t.starts_with("studio"));
        assert_eq!(truncate_middle("abcdef", 5.0, mono), "");
        let t = truncate_middle("x.verylongextension", 60.0, mono);
        assert!(mono(&t) <= 60.0);
        assert_eq!(truncate_middle_chars("studio_hero_final.png", 10), "stud\u{2026}al.png");
        assert_eq!(truncate_middle_chars("a.png", 10), "a.png");
    }
}
