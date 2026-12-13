//! Preview sizing: the long edge `e` a session asks codecs for, from the
//! number of files N and the pixels of the monitor the slab is on.
//!
//! ```text
//! T_L    = longest tile edge of the tile solver for N on the work area (N = 1: its long side)
//! need   = 1.5·T_L                       a 3:2 image cover-cropped into the tile is never upsampled
//! budget = min(2048, sqrt(8 Mi px / N))  N·e² ≤ 8 Mi px: RGBA previews stay within 32 MiB
//! e      = min(ladder_ceil(need), ladder_floor(budget)); N > 100: no previews
//! ```

use lighter_plugin_sdk::common::PREVIEW_EDGE_MAX;

/// Preview long edges a session asks for.
pub const PREVIEW_LADDER: [u32; 9] = [128, 192, 256, 384, 512, 768, 1024, 1536, 2048];
/// More files than this show only the mosaic, so codecs are asked for no previews.
pub const MAX_PREVIEW_FILES: u64 = 100;
/// Pixels all of a session's previews may cover together (8 Mi px, 32 MiB as RGBA).
pub const PREVIEW_PIXEL_BUDGET: f64 = (8u64 << 20) as f64;

/// Narrowest tile side the solver lays out; below it the slab shows the compact mosaic.
const MIN_TILE_SIDE: f64 = 24.0;
/// Two costs closer than this are equal; the orientation breaks the tie.
const COST_TIE: f64 = 1e-9;

/// The preview long edge for a session of `files` files whose slab is on a monitor with
/// `work_area` pixels (width × height, physical pixels; the browser mirror passes the screen
/// size times the device pixel ratio). `None` for more than [`MAX_PREVIEW_FILES`] files (or
/// none), when codecs skip previews.
///
/// The result never grows with `files`, so a session can keep the smallest value it has used.
pub fn preview_edge(files: u64, work_area: (u32, u32)) -> Option<u32> {
    if files == 0 || files > MAX_PREVIEW_FILES {
        return None;
    }
    let need = 1.5 * longest_tile_edge(files as usize, f64::from(work_area.0.max(1)), f64::from(work_area.1.max(1)));
    let budget = (PREVIEW_PIXEL_BUDGET / files as f64).sqrt().min(f64::from(PREVIEW_EDGE_MAX));
    let ceil = PREVIEW_LADDER.iter().copied().find(|&rung| f64::from(rung) >= need).unwrap_or(PREVIEW_EDGE_MAX);
    let floor =
        PREVIEW_LADDER.iter().copied().rev().find(|&rung| f64::from(rung) <= budget).unwrap_or(PREVIEW_LADDER[0]);
    Some(ceil.min(floor))
}

/// Longest tile edge, in pixels, of the layout of `n` tiles on a `w × h` slab. The first
/// layout's orientation is Landscape when `w ≥ h`.
fn longest_tile_edge(n: usize, w: f64, h: f64) -> f64 {
    let landscape = w >= h;
    match n {
        0 | 1 => w.max(h),
        2 if landscape => (w / 2.0).max(h),
        2 => w.max(h / 2.0),
        _ => {
            let rows = balanced_rows(n, w, h, landscape);
            let k = n.div_ceil(rows);
            let short_rows = rows * k - n;
            // Short rows hold one tile fewer, so theirs are the widest tiles.
            let widest = if short_rows > 0 { w / (k - 1) as f64 } else { w / k as f64 };
            widest.max(h / rows as f64)
        }
    }
}

/// the row count R* for `n ≥ 3` tiles: the feasible R of least cost. When no R is
/// feasible (a slab too small for 24 px tiles, shown as the compact mosaic) the least costly R
/// of all still sizes the previews the mosaic keeps resident.
fn balanced_rows(n: usize, w: f64, h: f64, landscape: bool) -> usize {
    // τ(a) = clamp(a, 1/4, 4)^(−κ): the tile aspect (w/h) a slab of aspect a calls for, 0.46 at
    // 920 × 336 and 1 in a square.
    let kappa = (1.0f64 / 0.46).ln() / (920.0f64 / 336.0).ln();
    let tau = (w / h).clamp(0.25, 4.0).powf(-kappa);
    let mut best: Option<(usize, f64, bool)> = None;
    for rows in 1..=n {
        let k = n.div_ceil(rows);
        let short_rows = rows * k - n;
        if short_rows >= rows || (short_rows > 0 && k < 2) {
            continue;
        }
        let row_h = h / rows as f64;
        let full = (w / k as f64) / row_h;
        let mut cost = (rows - short_rows) as f64 * k as f64 * (full / tau).ln().abs();
        if short_rows > 0 {
            let short = (w / (k - 1) as f64) / row_h;
            cost += short_rows as f64 * (k - 1) as f64 * (short / tau).ln().abs();
        }
        cost /= n as f64;
        if short_rows > 0 {
            cost += 0.5 * (k as f64 / (k - 1) as f64).ln();
        }
        let feasible = row_h.min(w / k as f64) >= MIN_TILE_SIDE;
        let better = match best {
            None => true,
            Some((_, _, best_feasible)) if feasible != best_feasible => feasible,
            // Rows are tried in increasing order: on a tie Landscape keeps the fewer, Portrait
            // takes the more.
            Some((_, best_cost, _)) => cost < best_cost - COST_TIE || (!landscape && cost < best_cost + COST_TIE),
        };
        if better {
            best = Some((rows, cost, feasible));
        }
    }
    best.map_or(1, |(rows, _, _)| rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COUNTS: [u64; 8] = [1, 2, 3, 5, 10, 24, 50, 100];

    #[test]
    fn matches_the_design_table() {
        let small = [2048, 1536, 1536, 1024, 768, 384, 384, 192];
        let large = [2048, 2048, 1536, 1024, 768, 512, 384, 256];
        for (area, want) in [
            ((1366, 720), small),
            ((1280, 752), small),
            ((1920, 1032), large),
            ((2560, 1392), large),
            ((3840, 2112), large),
            ((7680, 4272), large),
            ((1080, 1872), large),
        ] {
            let got: Vec<u32> = COUNTS.iter().map(|&n| preview_edge(n, area).unwrap()).collect();
            assert_eq!(got, want, "{area:?}");
        }
    }

    #[test]
    fn no_previews_beyond_a_hundred_files() {
        assert_eq!(preview_edge(101, (3840, 2160)), None);
        assert_eq!(preview_edge(100_000, (3840, 2160)), None);
        assert_eq!(preview_edge(0, (3840, 2160)), None);
    }

    #[test]
    fn edges_come_from_the_ladder_and_never_grow_with_more_files() {
        for area in [(1366, 720), (1920, 1080), (1080, 1920), (3840, 2160), (800, 600), (100, 60), (1, 1)] {
            let mut last = u32::MAX;
            for n in 1..=MAX_PREVIEW_FILES {
                let e = preview_edge(n, area).unwrap();
                assert!(PREVIEW_LADDER.contains(&e), "{area:?} n={n}: {e}");
                assert!(e <= last, "{area:?}: e grew from {last} to {e} at n={n}");
                assert!((n as f64) * f64::from(e) * f64::from(e) <= PREVIEW_PIXEL_BUDGET, "{area:?} n={n}");
                last = e;
            }
        }
    }

    #[test]
    fn rows_follow_the_tile_solver() {
        // Switch points for N = 3 (column → [2,1] at 0.81 → [3] at 1.16) and N = 24 (3×[8]
        // from 1.48, 2×[12] from 2.19).
        let rows = |n: usize, w: f64, h: f64| balanced_rows(n, w, h, w >= h);
        assert_eq!(rows(3, 790.0, 1000.0), 3);
        assert_eq!(rows(3, 830.0, 1000.0), 2);
        assert_eq!(rows(3, 1170.0, 1000.0), 1);
        assert_eq!(rows(24, 1500.0, 1000.0), 3);
        assert_eq!(rows(24, 2200.0, 1000.0), 2);
        assert_eq!(longest_tile_edge(2, 1920.0, 1080.0), 1080.0);
        assert_eq!(longest_tile_edge(2, 1080.0, 1920.0), 1080.0);
        assert_eq!(longest_tile_edge(1, 1366.0, 720.0), 1366.0);
    }
}
