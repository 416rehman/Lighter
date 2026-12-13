//! Mosaic fill order, geometry and group bands.
//!
//! All geometry is in whole device pixels: squares, gutters, origins and band edges land on the
//! pixel grid at every scale, and `js/layout.js` computes the same integers.

use super::grid::{Orientation, cell_of};
use super::{PxRect, Rect, partition_edge};

/// Smallest square pitch, logical px (`max(2, round(2·s))` device px).
pub const MIN_PITCH: f64 = 2.0;
/// Pitch of aggregated squares once 2 px squares cannot hold every file (render 07).
pub const AGGREGATE_PITCH: f64 = 6.0;
/// A gutter separates squares whose pitch is at least this many logical px.
pub const GUTTER_FROM_PITCH: f64 = 5.0;
/// Bands never get shorter than this along the long axis (logical px).
pub const BAND_MIN_LENGTH: f64 = 4.0;
/// Group id of the trailing band that collects the groups that do not get a band of their own.
pub const OTHER_GROUP: u8 = 255;

/// How squares fill a band: Landscape fills columns top → bottom and sweeps right (render 07),
/// Portrait fills rows left → right and sweeps down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FillOrder {
    ColumnMajor,
    RowMajor,
}

impl FillOrder {
    pub fn for_orientation(o: Orientation) -> FillOrder {
        match o {
            Orientation::Landscape => FillOrder::ColumnMajor,
            Orientation::Portrait => FillOrder::RowMajor,
        }
    }

    /// The bit packed into `MosaicBand::layout[0]` (`minor | order << 31`).
    pub fn bit(self) -> u32 {
        match self {
            FillOrder::ColumnMajor => 0,
            FillOrder::RowMajor => 1,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            FillOrder::ColumnMajor => "column-major",
            FillOrder::RowMajor => "row-major",
        }
    }
}

/// Geometry of one band's mosaic, device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MosaicGeometry {
    /// Top-left of square 0.
    pub origin: (i32, i32),
    /// Full band width and height, including any spare pixels left by the nominal pitch.
    pub extent: (i32, i32),
    /// Nominal pitch used to fit the grid. Actual edges come from `bounds`.
    pub pitch: i32,
    /// Nominal square side (`pitch − gutter`).
    pub cell: i32,
    pub gutter: i32,
    /// Squares along the fill direction (rows of a column in ColumnMajor).
    pub minor: u32,
    /// Lines of squares across the band (columns in ColumnMajor).
    pub major: u32,
    /// Files summarised by one square.
    pub k: u32,
    pub squares: u32,
    pub order: FillOrder,
}

impl MosaicGeometry {
    pub fn is_aggregated(&self) -> bool {
        self.k > 1
    }

    /// First rank on the given line of the balanced grid.
    pub fn start_rank(&self, line: u32) -> u32 {
        let lines = self.major.max(1);
        line * (self.squares / lines) + line.min(self.squares % lines)
    }

    /// Number of cells in this column (landscape) or row (portrait).
    pub fn slots(&self, line: u32) -> u32 {
        let lines = self.major.max(1);
        self.squares / lines + u32::from(line < self.squares % lines)
    }

    /// Distribute the short final line across the entire band. The first `extra`
    /// lines have one more slot, keeping ranks contiguous in either fill order.
    fn line_slot(&self, rank: u32) -> (u32, u32, u32) {
        let lines = self.major.max(1);
        let n = (self.squares / lines).max(1);
        let extra = self.squares % lines;
        let split = extra * (n + 1);
        if rank < split {
            (rank / (n + 1), rank % (n + 1), n + 1)
        } else {
            (extra + (rank - split) / n, (rank - split) % n, n)
        }
    }

    /// (column, row) of square `rank`.
    pub fn cell_of(&self, rank: u32) -> (u32, u32) {
        let (major, m, _) = self.line_slot(rank);
        match self.order {
            FillOrder::ColumnMajor => (major, m),
            FillOrder::RowMajor => (m, major),
        }
    }

    /// Device-pixel bounds of the complete hit target. Every shared edge rounds once.
    pub fn bounds(&self, rank: u32) -> PxRect {
        let (line, slot, slots) = self.line_slot(rank);
        let (col, cols, row, rows) = match self.order {
            FillOrder::ColumnMajor => (line, self.major.max(1), slot, slots),
            FillOrder::RowMajor => (slot, slots, line, self.major.max(1)),
        };
        let (w, h) = self.extent;
        let x = partition_edge(col, w, cols);
        let y = partition_edge(row, h, rows);
        let right = partition_edge(col + 1, w, cols);
        let bottom = partition_edge(row + 1, h, rows);
        PxRect::new(self.origin.0 + x, self.origin.1 + y, right - x, bottom - y)
    }

    /// Top-left of square `rank`, device px.
    pub fn square_origin(&self, rank: u32) -> (i32, i32) {
        let r = self.bounds(rank);
        (r.x, r.y)
    }

    /// Square `rank` as a logical rect, including any queued gutter.
    pub fn square_rect(&self, rank: u32, scale: f32) -> Rect {
        self.bounds(rank).to_logical(scale)
    }

    /// Square under the device-pixel point. The last slot reaches each band edge.
    pub fn square_at(&self, x: f64, y: f64) -> Option<u32> {
        let (ox, oy) = self.origin;
        let (w, h) = self.extent;
        if self.major == 0 || !PxRect::new(ox, oy, w, h).contains(x, y) {
            return None;
        }
        let (dx, dy) = (x - f64::from(ox), y - f64::from(oy));
        let (a, len, b, cross) = match self.order {
            FillOrder::ColumnMajor => (dx, w, dy, h),
            FillOrder::RowMajor => (dy, h, dx, w),
        };
        let line = cell_of(a, len, self.major);
        Some(self.start_rank(line) + cell_of(b, cross, self.slots(line)))
    }

    /// File ranks (within the band) covered by square `rank`.
    pub fn files_of(&self, rank: u32, count: u64) -> std::ops::Range<u64> {
        let k = u64::from(self.k);
        let start = u64::from(rank) * k;
        start.min(count)..(start + k).min(count)
    }
}

/// Mosaic geometry for `count` files in `band` (px) at scale `s`:
///
/// ```text
/// (L_major, L_minor) = ColMajor ? (w, h) : (h, w)
/// p_min = max(2, round(2·s));  p0 = max(p_min, floor(sqrt(w·h / count)))
/// fits(p) ⇔ floor(L_minor/p) > 0 and ceil(count / floor(L_minor/p)) ≤ floor(L_major/p)
/// fits(p_min): p = largest fitting p in [p_min, p0] (binary search), k = 1
/// else:        p = round(6·s), k = ceil(count / (floor(L_minor/p)·floor(L_major/p)))
/// gutter = p ≥ 5·s ? max(1, round(s)) : 0; each line fills the band edge to edge
/// ```
///
/// Below the minimum window a band can be thinner than the aggregate pitch; the pitch then
/// shrinks to the band (at least 1 px) so the layout stays total.
pub fn mosaic_geometry(band: PxRect, count: u64, s: f64, order: FillOrder) -> MosaicGeometry {
    let (w, h) = (i64::from(band.w.max(0)), i64::from(band.h.max(0)));
    let origin = (band.x, band.y);
    let extent = (band.w.max(0), band.h.max(0));
    let (l_major, l_minor) = match order {
        FillOrder::ColumnMajor => (w, h),
        FillOrder::RowMajor => (h, w),
    };
    let p_min = ((MIN_PITCH * s).round() as i64).max(2);
    if count == 0 || w == 0 || h == 0 {
        let p = p_min as i32;
        return MosaicGeometry {
            origin,
            extent,
            pitch: p,
            cell: p,
            gutter: 0,
            minor: 1,
            major: 0,
            k: 1,
            squares: 0,
            order,
        };
    }
    let fits = |p: i64| -> bool {
        let minor = l_minor / p;
        minor > 0 && ceil_div(count as i64, minor) <= l_major / p
    };
    let (pitch, k) = if fits(p_min) {
        let p0 = (((w * h) as f64 / count as f64).sqrt().floor() as i64).max(p_min);
        // fits is monotone: shrinking the pitch only adds room.
        let (mut lo, mut hi) = (p_min, p0);
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            if fits(mid) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        (lo, 1i64)
    } else {
        let p = ((AGGREGATE_PITCH * s).round() as i64).max(1).min(l_minor).min(l_major).max(1);
        let capacity = (l_minor / p) * (l_major / p);
        (p, ceil_div(count as i64, capacity.max(1)))
    };
    let minor = (l_minor / pitch).max(1);
    let squares = ceil_div(count as i64, k);
    let major = ceil_div(squares, minor);
    let gutter = if pitch as f64 >= GUTTER_FROM_PITCH * s { (s.round() as i64).max(1) } else { 0 };
    MosaicGeometry {
        origin,
        extent,
        pitch: pitch as i32,
        cell: (pitch - gutter) as i32,
        gutter: gutter as i32,
        minor: minor as u32,
        major: major as u32,
        k: k as u32,
        squares: squares as u32,
        order,
    }
}

/// `⌈a / b⌉` for `a ≥ 0`, `b > 0`.
fn ceil_div(a: i64, b: i64) -> i64 {
    (a + b - 1) / b
}

/// One group's count, input to [`bands`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BandInput {
    pub group: u8,
    pub count: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Band {
    /// The group, or [`OTHER_GROUP`] for the merged trailing band.
    pub group: u8,
    pub count: u64,
    pub rect: PxRect,
}

/// Groups that keep a band of their own when `L` px must hold `groups` bands of at least
/// `round(4·s)` px: all of them, or the `G_max − 1` largest (by count, then group id) with
/// the rest merged into one trailing "Other" band. Returns the kept group ids.
pub fn kept_groups(inputs: &[BandInput], length_px: i32, s: f64) -> Vec<u8> {
    let groups: Vec<BandInput> = inputs.iter().copied().filter(|b| b.count > 0).collect();
    let min = ((BAND_MIN_LENGTH * s).round() as i64).max(1);
    let g_max = (i64::from(length_px.max(1)) / min).max(1) as usize;
    if groups.len() <= g_max {
        return groups.iter().map(|g| g.group).collect();
    }
    let mut by_size = groups;
    by_size.sort_by(|a, b| b.count.cmp(&a.count).then(a.group.cmp(&b.group)));
    by_size.truncate(g_max - 1);
    by_size.iter().map(|g| g.group).collect()
}

/// Bands along the slab's long axis: vertical slices left → right in
/// Landscape, horizontal slices top → bottom in Portrait, in group order. Lengths are
/// proportional to the counts by water-filling with a minimum of `min(round(4·s), floor(L/G))`
/// px; edges are cumulative rounded sums and the last edge is the slab edge, so the bands tile
/// `area` exactly. Groups beyond `G_max = floor(L / round(4·s))` merge into a trailing
/// [`OTHER_GROUP`] band.
pub fn bands(inputs: &[BandInput], area: PxRect, s: f64, orientation: Orientation) -> Vec<Band> {
    let length = match orientation {
        Orientation::Landscape => area.w,
        Orientation::Portrait => area.h,
    };
    let mut groups: Vec<BandInput> = inputs.iter().copied().filter(|b| b.count > 0).collect();
    groups.sort_by_key(|b| b.group);
    if groups.is_empty() || length <= 0 {
        return Vec::new();
    }
    let kept = kept_groups(&groups, length, s);
    if kept.len() < groups.len() {
        let other: u64 = groups.iter().filter(|g| !kept.contains(&g.group)).map(|g| g.count).sum();
        groups.retain(|g| kept.contains(&g.group));
        groups.push(BandInput { group: OTHER_GROUP, count: other });
    }
    let l = f64::from(length.max(0));
    let n = groups.len();
    let min = ((BAND_MIN_LENGTH * s).round().max(1.0)).min((l / n as f64).floor());
    let mut lengths = vec![0.0f64; n];
    let mut clamped = vec![false; n];
    // Water-filling: clamp the small bands to the minimum, share the rest proportionally.
    loop {
        let free_l = l - min * clamped.iter().filter(|&&c| c).count() as f64;
        let free_n: u64 = groups.iter().zip(&clamped).filter(|(_, c)| !**c).map(|(g, _)| g.count).sum();
        let mut changed = false;
        for (i, g) in groups.iter().enumerate() {
            if clamped[i] {
                lengths[i] = min;
                continue;
            }
            lengths[i] = free_l * g.count as f64 / free_n.max(1) as f64;
            if lengths[i] < min {
                clamped[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut out = Vec::with_capacity(n);
    let mut acc = 0.0f64;
    let mut prev_edge = 0i32;
    for (i, g) in groups.iter().enumerate() {
        acc += lengths[i];
        // `floor(x + 0.5)`, the rounding of every shared edge, as in `js/layout.js`.
        let edge = if i + 1 == n { length } else { ((acc + 0.5).floor() as i32).clamp(prev_edge, length) };
        let rect = match orientation {
            Orientation::Landscape => PxRect::new(area.x + prev_edge, area.y, edge - prev_edge, area.h),
            Orientation::Portrait => PxRect::new(area.x, area.y + prev_edge, area.w, edge - prev_edge),
        };
        out.push(Band { group: g.group, count: g.count, rect });
        prev_edge = edge;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT: PxRect = PxRect::new(0, 0, 920, 336);

    fn geo(w: i32, h: i32, count: u64, s: f64, order: FillOrder) -> MosaicGeometry {
        mosaic_geometry(PxRect::new(0, 0, w, h), count, s, order)
    }

    #[test]
    fn reference_values_at_920x336() {
        let g = geo(920, 336, 101, 1.0, FillOrder::ColumnMajor);
        assert_eq!((g.pitch, g.minor, g.major, g.k), (54, 6, 17, 1));
        let g = geo(920, 336, 1_000, 1.0, FillOrder::ColumnMajor);
        assert_eq!((g.pitch, g.minor, g.major), (17, 19, 53));
        let g = geo(920, 336, 10_000, 1.0, FillOrder::ColumnMajor);
        assert_eq!((g.pitch, g.k), (5, 1));
        let g = geo(920, 336, 1_000_000, 1.0, FillOrder::ColumnMajor);
        assert_eq!((g.pitch, g.minor, g.k, g.major), (6, 56, 117, 153));
        assert_eq!((g.cell, g.gutter), (5, 1));
    }

    #[test]
    fn portrait_is_the_transpose() {
        for count in [101u64, 1_000, 10_000, 77_777, 1_000_000] {
            let a = geo(920, 336, count, 1.0, FillOrder::ColumnMajor);
            let b = geo(336, 920, count, 1.0, FillOrder::RowMajor);
            assert_eq!((a.pitch, a.minor, a.major, a.k, a.squares), (b.pitch, b.minor, b.major, b.k, b.squares));
            assert_eq!((a.origin.0, a.origin.1), (b.origin.1, b.origin.0));
            for rank in [0, 1, a.minor, a.squares - 1] {
                let (x, y) = a.square_origin(rank);
                let (bx, by) = b.square_origin(rank);
                assert_eq!((x, y), (by, bx));
            }
        }
    }

    #[test]
    fn geometry_fits_for_any_count_and_scale() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0] {
            for (w, h) in [(560, 220), (920, 336), (3840, 2160), (1, 1), (4, 900), (900, 4), (3, 3)] {
                for order in [FillOrder::ColumnMajor, FillOrder::RowMajor] {
                    for n in [1u64, 2, 101, 500, 10_000, 1_000_000] {
                        let g = geo(w, h, n, s, order);
                        assert!(g.pitch >= 1 && g.cell >= 1 && g.minor >= 1);
                        assert!(g.squares >= 1);
                        let (cols, rows) = match order {
                            FillOrder::ColumnMajor => (g.major, g.minor),
                            FillOrder::RowMajor => (g.minor, g.major),
                        };
                        assert!(cols as i32 * g.pitch - g.gutter <= w.max(1), "{w}x{h} {n} {g:?}");
                        assert!(rows as i32 * g.pitch - g.gutter <= h.max(1), "{w}x{h} {n} {g:?}");
                        assert!(u64::from(g.squares) * u64::from(g.k) >= n);
                        assert!(g.squares <= g.minor * g.major);
                    }
                }
            }
        }
    }

    #[test]
    fn hit_testing_round_trips_in_both_orders() {
        for order in [FillOrder::ColumnMajor, FillOrder::RowMajor] {
            let band = PxRect::new(100, 0, 600, 336);
            for n in [101u64, 4_321, 1_000_000] {
                let g = mosaic_geometry(band, n, 1.0, order);
                for rank in [0, 1, g.minor, g.squares / 2, g.squares - 1] {
                    let (x, y) = g.square_origin(rank);
                    let c = f64::from(g.cell) * 0.5;
                    assert_eq!(g.square_at(f64::from(x) + c, f64::from(y) + c), Some(rank));
                }
                assert_eq!(g.square_at(99.0, 10.0), None);
                assert_eq!(g.files_of(g.squares - 1, n).end, n);
            }
        }
    }

    #[test]
    fn every_cell_fills_its_band_and_inverts_at_both_corners() {
        for (w, h) in [(920, 336), (101, 211), (7, 55), (1, 1)] {
            let band = PxRect::new(13, 7, w, h);
            for count in [1, 101, 120, 127, 500, 1_000_000] {
                for order in [FillOrder::ColumnMajor, FillOrder::RowMajor] {
                    let g = mosaic_geometry(band, count, 1.0, order);
                    let mut covered = 0;
                    for rank in 0..g.squares {
                        let r = g.bounds(rank);
                        assert!(r.w > 0 && r.h > 0);
                        covered += r.area();
                        assert_eq!(g.square_at(r.x.into(), r.y.into()), Some(rank));
                        assert_eq!(g.square_at(f64::from(r.right()) - 0.01, f64::from(r.bottom()) - 0.01), Some(rank));
                    }
                    assert_eq!(covered, band.area());
                    assert_eq!(g.square_at(band.right().into(), band.y.into()), None);
                }
            }
        }
    }

    #[test]
    fn empty_bands_have_no_squares() {
        for (w, h, n) in [(0, 336, 10u64), (920, 0, 10), (920, 336, 0)] {
            let g = geo(w, h, n, 1.0, FillOrder::ColumnMajor);
            assert_eq!((g.squares, g.major), (0, 0));
            assert_eq!(g.square_at(0.5, 0.5), None);
        }
    }

    #[test]
    fn fractional_scales_keep_squares_on_pixels() {
        let g = mosaic_geometry(PxRect::new(0, 0, 3840, 2160), 1_000_000, 1.5, FillOrder::ColumnMajor);
        assert_eq!((g.pitch, g.gutter, g.k), (9, 2, 10));
    }

    #[test]
    fn bands_are_proportional_clamped_and_exact() {
        let b = bands(
            &[BandInput { group: 1, count: 100 }, BandInput { group: 0, count: 500 }],
            DEFAULT,
            1.0,
            Orientation::Landscape,
        );
        assert_eq!(b[0].group, 0);
        assert_eq!(b[0].rect.w, 767);
        assert_eq!(b[0].rect.w + b[1].rect.w, 920);
        let b = bands(
            &[BandInput { group: 0, count: 1_000_000 }, BandInput { group: 4, count: 3 }],
            DEFAULT,
            1.0,
            Orientation::Landscape,
        );
        assert_eq!(b[1].rect.w, 4);
        assert_eq!(b[1].rect.right(), 920);
        let p = bands(
            &[BandInput { group: 1, count: 100 }, BandInput { group: 0, count: 500 }],
            PxRect::new(0, 0, 336, 920),
            1.0,
            Orientation::Portrait,
        );
        assert_eq!((p[0].rect.h, p[0].rect.w), (767, 336));
        assert_eq!(p[1].rect.bottom(), 920);
    }

    #[test]
    fn many_groups_merge_into_other() {
        let many: Vec<_> =
            (0..100).map(|g| BandInput { group: g, count: if g == 0 { 10_000 } else { 1 + g as u64 } }).collect();
        let b = bands(&many, PxRect::new(0, 0, 360, 200), 1.0, Orientation::Landscape);
        assert_eq!(b.len(), 90, "G_max = 360 / 4");
        let other = b.last().unwrap();
        assert_eq!(other.group, OTHER_GROUP);
        assert!(b[..89].windows(2).all(|w| w[0].group < w[1].group), "kept bands in group order");
        assert_eq!(b.iter().map(|x| x.count).sum::<u64>(), many.iter().map(|x| x.count).sum::<u64>());
        assert!(b.iter().all(|x| x.rect.w >= 4));
        assert_eq!(other.rect.right(), 360);
        // The merged groups are the smallest ones.
        let kept = kept_groups(&many, 360, 1.0);
        assert!(kept.contains(&0) && kept.contains(&99) && !kept.contains(&1));
        // 100 groups fit 2× without merging (G_max = 560 / 8 = 70 → merge).
        let b2 = bands(&many, PxRect::new(0, 0, 1120, 440), 2.0, Orientation::Landscape);
        assert_eq!(b2.len(), 100);
        assert!(b2.iter().all(|x| x.rect.w >= 8));
    }
}
