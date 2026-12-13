//! Orientation with hysteresis, the balanced-row tile solver, integer
//! device-pixel tile edges, O(1) hit testing and keyboard neighbours.
//!
//! Inputs are the slab in device pixels and the scale factor; every comparison is in `f64` and
//! every edge an integer so `js/layout.js` reproduces the same layout bit for bit.

use super::{PER_FILE_MAX, PxRect, partition_edge};

/// `ln(1/0.46) / ln(920/336)`: the exponent that makes the target tile aspect 0.46 at the
/// reference slab (render 06) and 1 in a square.
pub const KAPPA: f64 = 0.770_929_903_305_358_8;
/// Orientation flips only past `a > 1.15` (to Landscape) or `a < 1/1.15` (to Portrait).
pub const ORIENTATION_HYSTERESIS: f64 = 1.15;
/// Smallest tile side (logical px) a fresh layout accepts; below it the slab turns into the
/// compact mosaic, which it leaves only once every side reaches [`TILE_MIN_EXIT`].
pub const TILE_MIN: f64 = 24.0;
/// Leaving the compact mosaic, and displacing a remembered row count, needs this side.
pub const TILE_MIN_EXIT: f64 = 28.0;
/// A remembered row count survives while every side stays at least this large, so an edge
/// dragged ±2 px around a fresh layout (sides ≥ 24) never changes it.
pub const TILE_MIN_KEEP: f64 = 20.0;
/// Cost added for a set of short rows: `μ·ln(k/(k−1))`.
pub const SHORT_ROW_PENALTY: f64 = 0.5;
/// A remembered row count survives while its cost is within this of the optimum.
pub const ROW_HYSTERESIS: f64 = 0.10;
/// Costs closer than this are ties.
const TIE: f64 = 1e-9;

/// Which way the slab's long axis runs. Stateful: see [`Orientation::next`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Orientation {
    Landscape,
    Portrait,
}

impl Orientation {
    /// First layout: `a ≥ 1` is Landscape. Afterwards the orientation turns only when the
    /// aspect crosses 1.15 in the other direction, so a square-ish window never flickers.
    pub fn next(prev: Option<Orientation>, w: f64, h: f64) -> Orientation {
        let a = aspect(w, h);
        match prev {
            None if a >= 1.0 => Orientation::Landscape,
            None => Orientation::Portrait,
            Some(Orientation::Landscape) if a < 1.0 / ORIENTATION_HYSTERESIS => Orientation::Portrait,
            Some(Orientation::Portrait) if a > ORIENTATION_HYSTERESIS => Orientation::Landscape,
            Some(o) => o,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Orientation::Landscape => "landscape",
            Orientation::Portrait => "portrait",
        }
    }
}

/// `w/h`, total for empty sides: 1 when both are empty, infinite when only `h` is.
pub fn aspect(w: f64, h: f64) -> f64 {
    match (w > 0.0, h > 0.0) {
        (false, false) => 1.0,
        (_, false) => f64::INFINITY,
        _ => w.max(0.0) / h,
    }
}

/// Target tile aspect (w/h) for a slab of aspect `a`: 0.46 at 920 × 336, 1 in a square, and
/// `τ(1/a) = 1/τ(a)` so portrait is landscape transposed.
pub fn tau(a: f64) -> f64 {
    a.clamp(0.25, 4.0).powf(-KAPPA)
}

/// Balanced rows: `rows` rows, the first `rows − short_rows` holding `k` tiles, the rest
/// `k − 1`. Row `r` is `slab_h / rows` tall and splits the slab width evenly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GridSpec {
    pub n: u32,
    pub rows: u32,
    pub k: u32,
    pub short_rows: u32,
}

impl GridSpec {
    /// The arrangement of `n` files in `rows` rows, or `None` when it would need empty rows.
    pub fn new(n: u32, rows: u32) -> Option<GridSpec> {
        if n == 0 || rows == 0 || rows > n {
            return None;
        }
        let k = n.div_ceil(rows);
        let d = rows * k - n;
        // d < rows always holds; short rows need at least one tile.
        if d > 0 && k < 2 {
            return None;
        }
        Some(GridSpec { n, rows, k, short_rows: d })
    }

    pub fn full_rows(&self) -> u32 {
        self.rows - self.short_rows
    }

    pub fn row_len(&self, r: u32) -> u32 {
        if r < self.full_rows() { self.k } else { self.k - 1 }
    }

    /// Index of the first tile in row `r`.
    pub fn row_start(&self, r: u32) -> u32 {
        r * self.k - r.saturating_sub(self.full_rows())
    }

    /// Row of tile `i`, O(1).
    pub fn row_of(&self, i: u32) -> u32 {
        let full = self.full_rows() * self.k;
        if i < full { i / self.k } else { self.full_rows() + (i - full) / (self.k - 1).max(1) }
    }

    /// Tiles per row, top to bottom.
    pub fn row_lengths(&self) -> Vec<u32> {
        (0..self.rows).map(|r| self.row_len(r)).collect()
    }

    /// Smallest tile side of the arrangement in a `w × h` slab (any unit).
    pub fn min_side(&self, w: f64, h: f64) -> f64 {
        (h / f64::from(self.rows)).min(w / f64::from(self.k))
    }

    /// Longest tile edge (short rows hold the widest tiles).
    pub fn longest_edge(&self, w: f64, h: f64) -> f64 {
        let widest = if self.short_rows > 0 { w / f64::from(self.k - 1) } else { w / f64::from(self.k) };
        widest.max(h / f64::from(self.rows))
    }

    /// Cost in a `w × h` slab with target `τ(w/h)`. The expression order matches
    /// `rowCost` in `js/layout.js` so both pick the same rows at ties.
    pub fn cost(&self, w: f64, h: f64, target: f64) -> f64 {
        let row_h = h / f64::from(self.rows);
        let misfit = |c: f64| (w / c / row_h / target).ln().abs();
        let (k, d) = (f64::from(self.k), f64::from(self.short_rows));
        let mut cost = (f64::from(self.rows) - d) * k * misfit(k);
        if self.short_rows > 0 {
            cost += d * (k - 1.0) * misfit(k - 1.0);
        }
        cost /= f64::from(self.n);
        if self.short_rows > 0 {
            cost += SHORT_ROW_PENALTY * (k / (k - 1.0)).ln();
        }
        cost
    }
}

/// The fixed arrangements below the solver: one tile, or two side by side (Landscape) or
/// stacked (Portrait).
fn fixed(n: u32, orientation: Orientation) -> GridSpec {
    match (n, orientation) {
        (2, Orientation::Portrait) => GridSpec { n: 2, rows: 2, k: 1, short_rows: 0 },
        (2, Orientation::Landscape) => GridSpec { n: 2, rows: 1, k: 2, short_rows: 0 },
        _ => GridSpec { n: 1, rows: 1, k: 1, short_rows: 0 },
    }
}

/// The least-cost row count whose tiles are at least `min_tile` on both sides; ties go to fewer
/// rows in Landscape and more in Portrait. Returns the grid and its cost.
fn best_grid(n: u32, w: f64, h: f64, orientation: Orientation, target: f64, min_tile: f64) -> Option<(GridSpec, f64)> {
    let mut best: Option<(GridSpec, f64)> = None;
    for rows in 1..=n {
        let Some(g) = GridSpec::new(n, rows) else { continue };
        if g.min_side(w, h) < min_tile {
            continue;
        }
        let c = g.cost(w, h, target);
        let better = match best {
            None => true,
            Some((_, bc)) => c < bc - TIE || ((c - bc).abs() < TIE && orientation == Orientation::Portrait),
        };
        if better {
            best = Some((g, c));
        }
    }
    best
}

/// Solves the tile arrangement of `n ≤ 100` files in a `w × h` slab (logical px).
///
/// `prev_rows` is the remembered row count for this `n`; `compact` is set while the slab shows
/// the compact mosaic. Feasibility has hysteresis on both sides:
/// - fresh (nothing remembered): the least-cost row count with every side ≥ [`TILE_MIN`];
/// - remembered rows survive while every side is ≥ [`TILE_MIN_KEEP`], and only a row count
///   whose sides are ≥ [`TILE_MIN_EXIT`] and that costs more than [`ROW_HYSTERESIS`] less
///   displaces them;
/// - leaving the compact mosaic needs every side ≥ [`TILE_MIN_EXIT`].
///
/// Returns `None` when no row count qualifies (the compact mosaic).
pub fn solve_grid(
    n: u32,
    w: f64,
    h: f64,
    orientation: Orientation,
    prev_rows: Option<u32>,
    compact: bool,
) -> Option<GridSpec> {
    if n == 0 {
        return None;
    }
    if n <= 2 {
        return Some(fixed(n, orientation));
    }
    let target = tau(aspect(w, h));
    let remembered = prev_rows.and_then(|r| GridSpec::new(n, r));
    if !compact
        && let Some(m) = remembered
        && m.min_side(w, h) >= TILE_MIN_KEEP
    {
        return Some(match best_grid(n, w, h, orientation, target, TILE_MIN_EXIT) {
            Some((g, c)) if m.cost(w, h, target) > c + ROW_HYSTERESIS => g,
            _ => m,
        });
    }
    let min_tile = if compact { TILE_MIN_EXIT } else { TILE_MIN };
    let (g, c) = best_grid(n, w, h, orientation, target, min_tile)?;
    if let Some(m) = remembered.filter(|m| m.rows != g.rows)
        && m.min_side(w, h) >= min_tile
        && m.cost(w, h, target) <= c + ROW_HYSTERESIS
    {
        return Some(m);
    }
    Some(g)
}

/// How the slab shows its files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arrangement {
    Idle,
    /// One tile per file (N ≤ 100).
    Tiles(GridSpec),
    /// N ≤ 100 in a slab too small for tiles: one mosaic square per file, previews kept.
    Compact,
    /// N > 100: the micro mosaic (one band, or GROUPED bands).
    Mosaic,
}

/// The slab layout keeps these values between frames to prevent flicker near thresholds.
/// The idle field tracks its title size separately.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LayoutMemory {
    pub orientation: Option<Orientation>,
    /// `(n, rows)` of the last tile layout.
    pub grid: Option<(u32, u32)>,
    /// The slab fell back to the compact mosaic.
    pub compact: bool,
    /// Percent labels shown, decided once per layout.
    pub percent_labels: Option<bool>,
}

/// Orientation and arrangement for `n` files in a `w × h` slab (logical px), updating the
/// hysteresis in `memory`. Same transitions as `resolveLayout` in `js/layout.js`.
pub fn resolve(n: u64, w: f64, h: f64, memory: &mut LayoutMemory) -> (Orientation, Arrangement) {
    let orientation = Orientation::next(memory.orientation, w, h);
    memory.orientation = Some(orientation);
    if n == 0 {
        return (orientation, Arrangement::Idle);
    }
    if n > PER_FILE_MAX {
        return (orientation, Arrangement::Mosaic);
    }
    let n = n as u32;
    if n <= 2 {
        memory.compact = false;
        return (orientation, Arrangement::Tiles(fixed(n, orientation)));
    }
    let prev = memory.grid.filter(|&(m, _)| m == n).map(|(_, r)| r);
    match solve_grid(n, w, h, orientation, prev, memory.compact) {
        Some(g) => {
            memory.compact = false;
            memory.grid = Some((n, g.rows));
            (orientation, Arrangement::Tiles(g))
        }
        None => {
            memory.compact = true;
            (orientation, Arrangement::Compact)
        }
    }
}

/// Tile rectangles in device pixels, in reading order. Edges are
/// `y_r = y0 + floor(r·H/R + 0.5)` and `x_i = x0 + floor(i·W/c + 0.5)`, so shared edges are
/// bit-identical and the tiles cover `area` exactly.
pub fn tile_rects_px(spec: &GridSpec, area: PxRect) -> Vec<PxRect> {
    let mut out = Vec::with_capacity(spec.n as usize);
    for r in 0..spec.rows {
        let y0 = area.y + partition_edge(r, area.h, spec.rows);
        let y1 = area.y + partition_edge(r + 1, area.h, spec.rows);
        let c = spec.row_len(r);
        for i in 0..c {
            let x0 = area.x + partition_edge(i, area.w, c);
            let x1 = area.x + partition_edge(i + 1, area.w, c);
            out.push(PxRect::new(x0, y0, x1 - x0, y1 - y0));
        }
    }
    out
}

/// The narrowest and the shortest tile of `rects` in logical px at scale `s`: the inputs of the
/// one percent-label decision per layout.
pub fn smallest_tile(rects: &[PxRect], s: f64) -> (f64, f64) {
    let w = rects.iter().map(|r| r.w).min().unwrap_or(0);
    let h = rects.iter().map(|r| r.h).min().unwrap_or(0);
    let s = s.max(1e-3);
    (f64::from(w) / s, f64::from(h) / s)
}

/// Index of `i` in `0..n` whose partition cell `[edge(i), edge(i+1))` holds `v`; O(1).
pub(super) fn cell_of(v: f64, len: i32, n: u32) -> u32 {
    let mut i = ((v * f64::from(n) / f64::from(len.max(1))).floor().max(0.0) as u32).min(n - 1);
    while i > 0 && v < f64::from(partition_edge(i, len, n)) {
        i -= 1;
    }
    while i + 1 < n && v >= f64::from(partition_edge(i + 1, len, n)) {
        i += 1;
    }
    i
}

/// The tile under the device-pixel point `(x, y)`, O(1): `row = floor(y·R/H)` and
/// `col = floor(x·c/W)`, corrected by one against the snapped edges.
pub fn tile_at(spec: &GridSpec, area: PxRect, x: f64, y: f64) -> Option<u32> {
    if !area.contains(x, y) {
        return None;
    }
    let r = cell_of(y - f64::from(area.y), area.h, spec.rows);
    let c = cell_of(x - f64::from(area.x), area.w, spec.row_len(r));
    Some(spec.row_start(r) + c)
}

/// Arrow-key directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavDir {
    Left,
    Right,
    Up,
    Down,
}

/// Keyboard neighbour of tile `i`: ←/→ step the index; ↑/↓ go to the adjacent row at the same
/// relative x, `i′ = s(r±1) + floor((i − s(r) + 0.5)·c(r±1)/c(r))`. Stays put at the edges.
pub fn neighbor(spec: &GridSpec, i: u32, dir: NavDir) -> u32 {
    let last = spec.n.saturating_sub(1);
    let i = i.min(last);
    match dir {
        NavDir::Left => i.saturating_sub(1),
        NavDir::Right => (i + 1).min(last),
        NavDir::Up | NavDir::Down => {
            let r = spec.row_of(i);
            let target = match dir {
                NavDir::Up if r > 0 => r - 1,
                NavDir::Down if r + 1 < spec.rows => r + 1,
                _ => return i,
            };
            let (c, ct) = (f64::from(spec.row_len(r)), f64::from(spec.row_len(target)));
            let rel = ((f64::from(i - spec.row_start(r)) + 0.5) * ct / c).floor() as u32;
            spec.row_start(target) + rel.min(spec.row_len(target) - 1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows for `n` at logical `w × h`, scale 1, fresh memory.
    fn rows(w: f64, h: f64, n: u32) -> Option<Vec<u32>> {
        let o = Orientation::next(None, w, h);
        solve_grid(n, w, h, o, None, false).map(|g| g.row_lengths())
    }

    fn expand(spec: &[(u32, u32)]) -> Vec<u32> {
        spec.iter().flat_map(|&(len, times)| std::iter::repeat_n(len, times as usize)).collect()
    }

    #[test]
    fn kappa_matches_its_definition() {
        let k = (1.0f64 / 0.46).ln() / (920.0f64 / 336.0).ln();
        assert_eq!(aspect(0.0, 0.0), 1.0);
        assert_eq!(aspect(5.0, 0.0), f64::INFINITY);
        assert!((k - KAPPA).abs() < 1e-15);
        assert!((tau(920.0 / 336.0) - 0.46).abs() < 1e-12);
        assert!((tau(1.0) - 1.0).abs() < 1e-12);
        assert!((tau(336.0 / 920.0) * tau(920.0 / 336.0) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn orientation_turns_with_hysteresis() {
        assert_eq!(Orientation::next(None, 920.0, 336.0), Orientation::Landscape);
        assert_eq!(Orientation::next(None, 600.0, 600.0), Orientation::Landscape);
        assert_eq!(Orientation::next(None, 599.0, 600.0), Orientation::Portrait);
        let l = Some(Orientation::Landscape);
        assert_eq!(Orientation::next(l, 880.0, 1000.0), Orientation::Landscape);
        assert_eq!(Orientation::next(l, 860.0, 1000.0), Orientation::Portrait);
        let p = Some(Orientation::Portrait);
        assert_eq!(Orientation::next(p, 1140.0, 1000.0), Orientation::Portrait);
        assert_eq!(Orientation::next(p, 1160.0, 1000.0), Orientation::Landscape);
    }

    #[test]
    fn grid_specs_are_balanced_with_short_rows_last() {
        for n in 3..=100u32 {
            for r in 1..=n {
                let Some(g) = GridSpec::new(n, r) else { continue };
                let lens = g.row_lengths();
                assert_eq!(lens.iter().sum::<u32>(), n);
                assert!(lens.windows(2).all(|w| w[0] >= w[1] && w[0] - w[1] <= 1), "{lens:?}");
                for i in 0..n {
                    let row = g.row_of(i);
                    assert!(g.row_start(row) <= i && i < g.row_start(row) + g.row_len(row));
                }
            }
        }
    }

    #[test]
    fn reference_rows_at_920x336() {
        for n in 3..=10 {
            assert_eq!(rows(920.0, 336.0, n), Some(vec![n]), "n {n}");
        }
        assert_eq!(rows(920.0, 336.0, 2), Some(vec![2]));
        assert_eq!(rows(920.0, 336.0, 11), Some(vec![11]));
        assert_eq!(rows(920.0, 336.0, 24), Some(vec![12, 12]));
    }

    #[test]
    fn two_files_follow_orientation() {
        assert_eq!(rows(400.0, 900.0, 2), Some(vec![1, 1]));
        assert_eq!(rows(900.0, 400.0, 2), Some(vec![2]));
    }

    #[test]
    fn infeasible_slabs_fall_back_to_compact() {
        let mut m = LayoutMemory::default();
        let (_, a) = resolve(50, 200.0, 120.0, &mut m);
        assert_eq!(a, Arrangement::Compact);
        // 24..28 keeps the compact mosaic; 28 leaves it.
        let (_, a) = resolve(5, 200.0, 120.0, &mut m);
        assert!(matches!(a, Arrangement::Tiles(_)), "5 files fit 28 px tiles in 200 × 120: {a:?}");
        let mut m = LayoutMemory { compact: true, ..LayoutMemory::default() };
        // 10 files in 250 × 52: [10] is 25 × 52 (feasible at 24, not at 28).
        let (_, a) = resolve(10, 250.0, 52.0, &mut m);
        assert_eq!(a, Arrangement::Compact);
        let mut fresh = LayoutMemory::default();
        assert!(matches!(resolve(10, 250.0, 52.0, &mut fresh).1, Arrangement::Tiles(_)));
    }

    #[test]
    fn remembered_rows_have_feasibility_hysteresis() {
        // 10 files in 250 × 80: fresh [10] is 25 × 80 (sides ≥ 24).
        let mut m = LayoutMemory::default();
        let (_, a) = resolve(10, 250.0, 80.0, &mut m);
        let Arrangement::Tiles(first) = a else { panic!("{a:?}") };
        assert_eq!(first.row_lengths(), vec![10]);
        // 2 px narrower the tiles are 24.8 → 24.6 → … down to 20 before the rows change.
        for w in [248.0, 246.0, 230.0, 200.0] {
            assert_eq!(resolve(10, w, 80.0, &mut m).1, Arrangement::Tiles(first), "kept at {w}");
        }
        assert_ne!(resolve(10, 199.0, 80.0, &mut m).1, Arrangement::Tiles(first), "below 20 the rows change");
        // A fresh layout at 199 × 80 never takes [10].
        assert_ne!(resolve(10, 199.0, 80.0, &mut LayoutMemory::default()).1, Arrangement::Tiles(first));
        // [4] in 100 × 60 is 25 wide: cheaper than [2,2], but a remembered [2,2] gives way only
        // to a row count whose sides reach 28.
        let o = Orientation::Landscape;
        assert_eq!(solve_grid(4, 100.0, 60.0, o, None, false).unwrap().rows, 1);
        assert_eq!(solve_grid(4, 100.0, 60.0, o, Some(2), false).unwrap().rows, 2);
        assert_eq!(solve_grid(4, 112.0, 60.0, o, Some(2), false).unwrap().rows, 1, "28 wide displaces it");
    }

    #[test]
    fn tiles_cover_the_slab_exactly() {
        for (w, h) in [(920, 336), (1381, 505), (561, 337), (360, 200), (5760, 3240), (1, 1), (37, 1900)] {
            let area = PxRect::new(3, 5, w, h);
            for n in 1..=100u32 {
                for rows in 1..=n {
                    let Some(g) = GridSpec::new(n, rows) else { continue };
                    let rects = tile_rects_px(&g, area);
                    assert_eq!(rects.len(), n as usize);
                    assert_eq!(rects.iter().map(|r| r.area()).sum::<i64>(), area.area());
                    for r in &rects {
                        assert!(r.x >= area.x && r.right() <= area.right() && r.w >= 0 && r.h >= 0);
                        assert!(r.y >= area.y && r.bottom() <= area.bottom());
                    }
                }
            }
        }
    }

    #[test]
    fn hit_testing_matches_the_rects() {
        let area = PxRect::new(0, 0, 1381, 505);
        for n in [3u32, 11, 24, 37, 64, 99, 100] {
            for rows in [1, 2, 3, 5] {
                let Some(g) = GridSpec::new(n, rows) else { continue };
                for (i, r) in tile_rects_px(&g, area).iter().enumerate() {
                    for (x, y) in [(r.x, r.y), (r.right() - 1, r.bottom() - 1), (r.x + r.w / 2, r.y + r.h / 2)] {
                        if r.w == 0 || r.h == 0 {
                            continue;
                        }
                        assert_eq!(tile_at(&g, area, f64::from(x) + 0.5, f64::from(y) + 0.5), Some(i as u32));
                    }
                }
            }
        }
        let g = GridSpec::new(24, 2).unwrap();
        assert_eq!(tile_at(&g, area, -1.0, 4.0), None);
        assert_eq!(tile_at(&g, area, 1381.0, 4.0), None);
    }

    #[test]
    fn neighbours_keep_relative_position() {
        // [3],[2]x4: 11 files in 360 × 640.
        let g = GridSpec::new(11, 5).unwrap();
        assert_eq!(g.row_lengths(), vec![3, 2, 2, 2, 2]);
        assert_eq!(neighbor(&g, 0, NavDir::Down), 3);
        assert_eq!(neighbor(&g, 2, NavDir::Down), 4);
        assert_eq!(neighbor(&g, 1, NavDir::Down), 4, "middle of three lands on the right half");
        assert_eq!(neighbor(&g, 4, NavDir::Up), 2);
        assert_eq!(neighbor(&g, 10, NavDir::Down), 10);
        assert_eq!(neighbor(&g, 0, NavDir::Up), 0);
        assert_eq!(neighbor(&g, 0, NavDir::Left), 0);
        assert_eq!(neighbor(&g, 10, NavDir::Right), 10);
        let g = GridSpec::new(24, 2).unwrap();
        assert_eq!(neighbor(&g, 5, NavDir::Down), 17);
        assert_eq!(neighbor(&g, 17, NavDir::Up), 5);
    }

    #[test]
    fn expanded_table_notation() {
        assert_eq!(expand(&[(3, 1), (2, 4)]), vec![3, 2, 2, 2, 2]);
    }
}
