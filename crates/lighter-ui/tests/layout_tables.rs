//! CPU layout tests cover grid and mosaic geometry, transposition, hysteresis, exact
//! coverage, very small windows and shared desktop and web fixtures.
//!
//! The fixture file `tests/fixtures/layout_fixtures.json` is generated from this crate's layout
//! functions and checked byte for byte; `js/layout.js` reads the same file. Regenerate it with
//! `LIGHTER_UPDATE_FIXTURES=1 cargo test -p lighter-ui --test layout_tables`.

use std::fmt::Write as _;

use lighter_ui::layout::compartment::{self, WindowMode};
use lighter_ui::layout::labels::{self, BandLabelForm, BandLabelWidths, FullLabelForm, FullLabelMetrics};
use lighter_ui::layout::mosaic::kept_groups;
use lighter_ui::layout::{
    Arrangement, BandInput, FillOrder, GridSpec, LayoutMemory, OTHER_GROUP, Orientation, PxRect, Rect, bands,
    mosaic_geometry, resolve, smallest_tile, solve_grid, tile_rects_px,
};
use lighter_ui::preview::preview_edge;

const SCALES: [f64; 8] = [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0];
const TEXT_SCALES: [f64; 4] = [1.0, 1.5, 2.25, 3.0];
const STATES: [u64; 9] = [1, 2, 3, 5, 10, 11, 24, 64, 100];

/// Logical window sizes shared with the web layout tests.
const SIZES: [(f64, f64); 37] = [
    (920.0, 336.0),
    (360.0, 200.0),
    (360.0, 640.0),
    (420.0, 900.0),
    (426.0, 216.0),
    (560.0, 220.0),
    (560.0, 1000.0),
    (427.0, 672.0),
    (640.0, 336.0),
    (683.0, 360.0),
    (800.0, 800.0),
    (853.0, 912.0),
    (960.0, 553.0),
    (480.0, 829.0),
    (1080.0, 936.0),
    (600.0, 600.0),
    (400.0, 900.0),
    (336.0, 920.0),
    (1280.0, 720.0),
    (1600.0, 200.0),
    (2560.0, 360.0),
    (1920.0, 1040.0),
    (1920.0, 1080.0),
    (3440.0, 1440.0),
    (2560.0, 1440.0),
    (3840.0, 2160.0),
    (7680.0, 2160.0),
    (7680.0, 4320.0),
    (390.0, 844.0),
    (844.0, 390.0),
    (1024.0, 1366.0),
    (1180.0, 820.0),
    (200.0, 120.0),
    (40.0, 1900.0),
    (1900.0, 40.0),
    (1.0, 1.0),
    (1000.0, 1.0),
];

/// "[25]x4", "[17,17,16]", "[3],[2]x4", "[7]x10,[6]x5" → row lengths.
fn rows(spec: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for part in spec.split(",[") {
        let part = part.trim_start_matches('[');
        let (list, times) = match part.split_once("]x") {
            Some((l, t)) => (l, t.parse::<usize>().unwrap()),
            None => (part.trim_end_matches(']'), 1),
        };
        let row: Vec<u32> = list.split(',').map(|v| v.trim().parse().unwrap()).collect();
        for _ in 0..times {
            out.extend_from_slice(&row);
        }
    }
    out
}

fn fresh(n: u64, w: f64, h: f64) -> (Orientation, Arrangement) {
    let mut memory = LayoutMemory::default();
    resolve(n, w, h, &mut memory)
}

fn row_lengths(a: Arrangement) -> Option<Vec<u32>> {
    match a {
        Arrangement::Tiles(g) => Some(g.row_lengths()),
        _ => None,
    }
}

#[test]
fn row_spec_parser() {
    assert_eq!(rows("[25]x4"), vec![25; 4]);
    assert_eq!(rows("[17,17,16]"), vec![17, 17, 16]);
    assert_eq!(rows("[3],[2]x4"), vec![3, 2, 2, 2, 2]);
    assert_eq!(rows("[7]x10,[6]x5"), [vec![7; 10], vec![6; 5]].concat());
    assert_eq!(rows("[2]x6,[1]"), [vec![2; 6], vec![1]].concat());
}

/// Slabs sharing a row of the table, and their (N, rows) pairs.
type GridRow = (&'static [(f64, f64)], &'static [(u64, &'static str)]);

/// Expected row and column counts for the grid solver.
#[test]
fn grid_table_matches_the_design() {
    let table: &[GridRow] = &[
        (
            &[(920.0, 336.0)],
            &[
                (2, "[2]"),
                (3, "[3]"),
                (4, "[4]"),
                (5, "[5]"),
                (6, "[6]"),
                (7, "[7]"),
                (8, "[8]"),
                (9, "[9]"),
                (10, "[10]"),
                (11, "[11]"),
                (13, "[7,6]"),
                (23, "[12,11]"),
                (24, "[12,12]"),
                (25, "[13,12]"),
                (37, "[13,12,12]"),
                (50, "[17,17,16]"),
                (64, "[22,21,21]"),
                (99, "[25,25,25,24]"),
                (100, "[25]x4"),
            ],
        ),
        (&[(560.0, 220.0)], &[(10, "[10]"), (11, "[6,5]"), (24, "[12,12]"), (64, "[16]x4"), (100, "[20]x5")]),
        (&[(360.0, 200.0)], &[(5, "[5]"), (6, "[3,3]"), (10, "[5,5]"), (24, "[8]x3"), (100, "[15,15,14,14,14,14,14]")]),
        (
            &[(400.0, 900.0)],
            &[(2, "[1,1]"), (5, "[1]x5"), (8, "[1]x8"), (10, "[2]x5"), (24, "[2]x12"), (64, "[4]x16"), (100, "[5]x20")],
        ),
        (&[(336.0, 920.0)], &[(10, "[1]x10"), (24, "[2]x12")]),
        (&[(600.0, 600.0)], &[(2, "[2]"), (3, "[2,1]"), (4, "[2,2]"), (9, "[3]x3"), (25, "[5]x5"), (100, "[10]x10")]),
        (&[(427.0, 672.0)], &[(5, "[2,2,1]"), (10, "[2]x5"), (24, "[3]x8"), (100, "[7]x10,[6]x5")]),
        (&[(1920.0, 1040.0)], &[(6, "[3,3]"), (24, "[8]x3"), (100, "[17]x4,[16]x2")]),
        (&[(1600.0, 200.0), (2560.0, 360.0)], &[(24, "[24]"), (100, "[50,50]")]),
        (
            &[(360.0, 640.0), (560.0, 1000.0)],
            &[(3, "[1]x3"), (6, "[2]x3"), (10, "[2]x5"), (11, "[3],[2]x4"), (24, "[3]x8"), (100, "[6]x15,[5]x2")],
        ),
        (
            &[(420.0, 900.0), (390.0, 844.0)],
            &[
                (6, "[1]x6"),
                (10, "[2]x5"),
                (11, "[2]x4,[1]x3"),
                (13, "[2]x6,[1]"),
                (24, "[3]x8"),
                (64, "[4]x16"),
                (100, "[5]x20"),
            ],
        ),
        (
            &[(800.0, 800.0)],
            &[
                (2, "[2]"),
                (3, "[2,1]"),
                (5, "[3,2]"),
                (10, "[4,3,3]"),
                (24, "[5]x4,[4]"),
                (64, "[8]x8"),
                (100, "[10]x10"),
            ],
        ),
        (
            &[(1280.0, 720.0), (1920.0, 1080.0), (2560.0, 1440.0)],
            &[
                (3, "[3]"),
                (5, "[5]"),
                (6, "[3,3]"),
                (10, "[5,5]"),
                (11, "[6,5]"),
                (24, "[8]x3"),
                (64, "[13]x4,[12]"),
                (100, "[17]x4,[16]x2"),
            ],
        ),
        (&[(3440.0, 1440.0)], &[(6, "[6]"), (10, "[5,5]"), (24, "[12,12]"), (64, "[16]x4"), (100, "[20]x5")]),
        (&[(7680.0, 2160.0)], &[(10, "[10]"), (13, "[13]"), (24, "[12,12]"), (64, "[22,21,21]"), (100, "[34,33,33]")]),
        (&[(844.0, 390.0)], &[(6, "[6]"), (10, "[5,5]"), (24, "[8]x3"), (64, "[16]x4"), (100, "[20]x5")]),
        (&[(1024.0, 1366.0)], &[(4, "[2,2]"), (5, "[2,2,1]"), (11, "[3]x3,[2]"), (24, "[4]x6"), (100, "[8]x9,[7]x4")]),
    ];
    let mut failures = Vec::new();
    for (sizes, cases) in table {
        for &(w, h) in *sizes {
            for &(n, spec) in *cases {
                let got = row_lengths(fresh(n, w, h).1);
                let want = rows(spec);
                if got.as_deref() != Some(&want[..]) {
                    failures.push(format!("{w}×{h} N={n}: want {want:?}, got {got:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "grid table mismatches:\n{}", failures.join("\n"));
}

#[test]
fn every_n_fits_the_minimum_window_and_200x120_falls_back() {
    for n in 1..=100u64 {
        assert!(row_lengths(fresh(n, 360.0, 200.0).1).is_some(), "N={n} at 360×200");
        let small = fresh(n, 200.0, 120.0).1;
        let feasible = solve_grid(n as u32, 200.0, 120.0, Orientation::Landscape, None, false).is_some();
        match small {
            Arrangement::Tiles(_) => assert!(feasible, "N={n}"),
            Arrangement::Compact => assert!(!feasible, "N={n}"),
            other => panic!("N={n} at 200×120: {other:?}"),
        }
    }
    assert_eq!(fresh(50, 200.0, 120.0).1, Arrangement::Compact);
}

/// Expected mosaic geometry at scale 1 unless noted.
#[test]
fn mosaic_table_matches_the_design() {
    let col = FillOrder::ColumnMajor;
    let row = FillOrder::RowMajor;
    let g = |w: i32, h: i32, n: u64, s: f64, o| mosaic_geometry(PxRect::new(0, 0, w, h), n, s, o);
    let a = g(920, 336, 101, 1.0, col);
    assert_eq!((a.pitch, a.minor, a.major), (54, 6, 17));
    let a = g(920, 336, 1_000, 1.0, col);
    assert_eq!((a.pitch, a.minor, a.major), (17, 19, 53));
    assert_eq!(g(920, 336, 10_000, 1.0, col).pitch, 5);
    let a = g(920, 336, 1_000_000, 1.0, col);
    assert_eq!((a.pitch, a.minor, a.k), (6, 56, 117));
    let b = g(336, 920, 1_000_000, 1.0, row);
    assert_eq!((b.pitch, b.minor, b.k), (6, 56, 117), "336 × 920 row-major gives the same numbers");
    assert_eq!(g(360, 200, 1_000, 1.0, col).pitch, 8);
    let a = g(360, 200, 1_000_000, 1.0, col);
    assert_eq!((a.pitch, a.k), (6, 506));
    let a = g(420, 900, 101, 1.0, row);
    assert_eq!((a.pitch, a.minor, a.major), (60, 7, 15));
    let a = g(420, 900, 1_000_000, 1.0, row);
    assert_eq!((a.pitch, a.minor, a.k), (6, 70, 96));
    let a = g(1920, 1080, 1_000_000, 1.0, col);
    assert_eq!((a.pitch, a.k), (6, 18));
    let a = g(3840, 2160, 1_000_000, 1.5, col);
    assert_eq!((a.pitch, a.gutter, a.k), (9, 2, 10), "2560 × 1440 at s 1.5");
    let a = g(3440, 1440, 1_000_000, 1.0, col);
    assert_eq!((a.pitch, a.k, a.gutter), (2, 1, 0));
    let a = g(7680, 2160, 1_000_000, 1.0, col);
    assert_eq!((a.pitch, a.k), (4, 1));
}

fn squares_inside(band: PxRect, count: u64, s: f64, order: FillOrder) {
    let geo = mosaic_geometry(band, count, s, order);
    if count == 0 || band.w == 0 || band.h == 0 {
        assert_eq!(geo.squares, 0);
        return;
    }
    assert_eq!(u64::from(geo.squares), count.div_ceil(u64::from(geo.k)), "{band:?} {count}");
    assert!(u64::from(geo.squares) * u64::from(geo.k) >= count);
    assert!(geo.cell >= 1 && geo.pitch >= 1 && geo.cell <= geo.pitch);
    for rank in [0, geo.squares / 2, geo.squares - 1] {
        let r = geo.bounds(rank);
        assert!(r.x >= band.x && r.y >= band.y, "{band:?} {count} rank {rank}: {r:?}");
        assert!(r.right() <= band.right() && r.bottom() <= band.bottom(), "{band:?} {count} rank {rank}");
        assert_eq!(geo.square_at(f64::from(r.x) + 0.5, f64::from(r.y) + 0.5), Some(rank));
    }
}

/// Every size, scale and count: tiles cover the slab exactly, mosaics stay inside their bands,
/// bands tile the slab, and nothing panics, even far below the minimum window.
#[test]
fn layout_is_total_and_covers_exactly() {
    for &(w, h) in &SIZES {
        for &s in &SCALES {
            let area = Rect::new(0.0, 0.0, w as f32, h as f32).to_px(s as f32);
            let (lw, lh) = (f64::from(area.w) / s, f64::from(area.h) / s);
            for n in STATES.iter().copied().chain([101, 1_000, 10_000, 1_000_000]) {
                let (o, a) = fresh(n, lw, lh);
                match a {
                    Arrangement::Tiles(spec) => {
                        let rects = tile_rects_px(&spec, area);
                        assert_eq!(rects.len() as u64, n);
                        let total: i64 = rects.iter().map(|r| r.area()).sum();
                        assert_eq!(total, area.area(), "{w}×{h}@{s} N={n}: tiles cover the slab");
                        // N ≤ 2 never falls back, so a 1 px slab may give an empty tile; N ≥ 3
                        // tiles are at least 24 on both sides.
                        let min = if n <= 2 { 0 } else { (24.0 * s).floor() as i32 - 1 };
                        assert!(rects.iter().all(|r| r.w >= min && r.h >= min), "{w}×{h}@{s} N={n}");
                        // Shared edges are bit-identical: each row starts where the last ended.
                        for pair in rects.windows(2) {
                            let (p, q) = (pair[0], pair[1]);
                            if p.y == q.y {
                                assert_eq!(p.right(), q.x);
                            } else {
                                assert_eq!(p.bottom(), q.y);
                            }
                        }
                        let lens = spec.row_lengths();
                        let (mx, mn) = (lens.iter().max().unwrap(), lens.iter().min().unwrap());
                        assert!(mx - mn <= 1 && lens.windows(2).all(|p| p[0] >= p[1]), "short rows last");
                    }
                    Arrangement::Compact | Arrangement::Mosaic => {
                        squares_inside(area, n, s, FillOrder::for_orientation(o));
                    }
                    Arrangement::Idle => unreachable!(),
                }
            }
            for groups in [2usize, 7, 100] {
                let inputs: Vec<BandInput> =
                    (0..groups).map(|g| BandInput { group: g as u8, count: 50 + (g as u64 * 7919) % 5000 }).collect();
                let o = fresh(1, lw, lh).0;
                let out = bands(&inputs, area, s, o);
                let total: i64 = out.iter().map(|b| b.rect.area()).sum();
                assert_eq!(total, area.area(), "{w}×{h}@{s} G={groups}: bands tile the slab");
                for b in &out {
                    assert!(b.rect.w >= 0 && b.rect.h >= 0);
                    squares_inside(b.rect, b.count, s, FillOrder::for_orientation(o));
                }
                let counted: u64 = out.iter().map(|b| b.count).sum();
                assert_eq!(counted, inputs.iter().map(|b| b.count).sum::<u64>(), "no file lost to a merge");
            }
            for &t in &TEXT_SCALES {
                let size = labels::title_size(lw, lh, t, None, |sz| 3.4 * sz);
                if let Some(sz) = size.size {
                    assert!(sz >= labels::TITLE_MIN && 3.4 * sz + 90.0 <= lw);
                }
                let (rx, ry) = labels::field_radii(lw, lh);
                assert!(rx.is_finite() && ry.is_finite() && rx >= 0.0 && ry >= 0.0);
            }
        }
    }
}

/// Grouped at 360 × 200: 100 groups merge into 89 bands plus "Other".
#[test]
fn other_merge_at_the_minimum_window() {
    let inputs: Vec<BandInput> = (0..100u8).map(|g| BandInput { group: g, count: 100 + u64::from(g) }).collect();
    let out = bands(&inputs, PxRect::new(0, 0, 360, 200), 1.0, Orientation::Landscape);
    assert_eq!(out.len(), 90);
    assert_eq!(out.last().unwrap().group, OTHER_GROUP);
    assert!(out.iter().all(|b| b.rect.w >= 4));
    let kept = kept_groups(&inputs, 360, 1.0);
    assert_eq!(kept.len(), 89);
    assert!(!kept.contains(&0) && kept.contains(&99), "the smallest groups merge");
    let at2 = bands(&inputs, PxRect::new(0, 0, 720, 400), 2.0, Orientation::Landscape);
    assert_eq!(at2.len(), 90, "the same at 200 %");
}

/// Any resize path that ends at 920 × 336 with 24 files gives [12, 12].
#[test]
fn layout_is_path_independent_at_the_reference_size() {
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = |lo: f64, hi: f64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        lo + (seed % 10_000) as f64 / 10_000.0 * (hi - lo)
    };
    for _ in 0..200 {
        let mut memory = LayoutMemory::default();
        for _ in 0..12 {
            let (w, h) = (next(360.0, 3000.0).round(), next(200.0, 2000.0).round());
            resolve(24, w, h, &mut memory);
        }
        // The user drags back towards the reference size in a few steps.
        for k in [0.5, 0.8, 0.95, 1.0] {
            let w = 920.0 + (next(-400.0, 1200.0) * (1.0 - k)).round();
            let h = 336.0 + (next(-120.0, 700.0) * (1.0 - k)).round();
            resolve(24, w, h, &mut memory);
        }
        let (o, a) = resolve(24, 920.0, 336.0, &mut memory);
        assert_eq!(o, Orientation::Landscape);
        assert_eq!(row_lengths(a), Some(vec![12, 12]));
    }
}

/// Alternating ±2 px for 12 steps changes no layout, orientation, label decision or title.
#[test]
fn jitter_changes_nothing() {
    let error_w = 42.0;
    let (baseline, cap) = (22.0, 10.2);
    for &(w, h) in SIZES.iter().filter(|(w, h)| *w >= 360.0 && *h >= 200.0) {
        for &n in &STATES {
            let mut memory = LayoutMemory::default();
            let first = resolve(n, w, h, &mut memory);
            let mut percent = None;
            let decide = |a: Arrangement, w: f64, h: f64, prev: Option<bool>| match a {
                Arrangement::Tiles(g) => {
                    let rects = tile_rects_px(&g, Rect::new(0.0, 0.0, w as f32, h as f32).to_px(1.0));
                    let (min_w, min_h) = smallest_tile(&rects, 1.0);
                    Some(labels::percent_labels_fit(min_w, min_h, error_w, baseline, cap, prev))
                }
                _ => None,
            };
            percent = decide(first.1, w, h, percent);
            let first_percent = percent;
            let mut win = Some(labels::title_win(w.min(h), None));
            let first_win = win;
            for step in 0..12 {
                let d = if step % 2 == 0 { 2.0 } else { -2.0 };
                let (jw, jh) = ((w + d).max(360.0), (h + d).max(200.0));
                let got = resolve(n, jw, jh, &mut memory);
                assert_eq!(got, first, "{w}×{h} N={n} step {step}");
                percent = decide(got.1, jw, jh, percent);
                assert_eq!(percent, first_percent, "{w}×{h} N={n} step {step}: percent labels");
                win = Some(labels::title_win(jw.min(jh), win));
                assert_eq!(win, first_win, "{w}×{h} step {step}: title");
            }
        }
    }
}

/// The solver at (W, H) and (H, W) is the transpose, apart from tie-breaks: a full grid of
/// R rows of k at (W, H) costs exactly what k rows of R cost at (H, W).
#[test]
fn transposed_slabs_transpose_the_grid() {
    for &(w, h) in SIZES.iter().filter(|(w, h)| *w >= 200.0 && *h >= 200.0) {
        for n in 3..=100u32 {
            let o = Orientation::next(None, w, h);
            let ot = Orientation::next(None, h, w);
            let (Some(a), Some(b)) = (solve_grid(n, w, h, o, None, false), solve_grid(n, h, w, ot, None, false)) else {
                assert_eq!(
                    solve_grid(n, w, h, o, None, false).is_some(),
                    solve_grid(n, h, w, ot, None, false).is_some(),
                    "{w}×{h} N={n}: feasibility transposes"
                );
                continue;
            };
            let target = |w: f64, h: f64| lighter_ui::layout::grid::tau(lighter_ui::layout::grid::aspect(w, h));
            let ca = a.cost(w, h, target(w, h));
            let cb = b.cost(h, w, target(h, w));
            if a.short_rows == 0 {
                let t = GridSpec::new(n, a.k).filter(|t| t.short_rows == 0 && t.k == a.rows).expect("full transpose");
                assert!(cb <= t.cost(h, w, target(h, w)) + 1e-9, "{w}×{h} N={n}");
                assert!((t.cost(h, w, target(h, w)) - ca).abs() < 1e-9, "{w}×{h} N={n}: transposed cost");
            }
            if a.short_rows == 0 && b.short_rows == 0 && (ca - cb).abs() > 1e-9 {
                panic!("{w}×{h} N={n}: {a:?} vs {b:?}");
            }
            if a.short_rows == 0 && b.short_rows == 0 && (b.rows, b.k) != (a.k, a.rows) {
                assert!((ca - cb).abs() < 1e-9, "{w}×{h} N={n}: only a tie may differ");
            }
        }
    }
}

/// Expected compartment layouts.
#[test]
fn compartment_plans_match_the_design() {
    let work = Rect::new(0.0, 0.0, 1920.0, 1032.0);
    let plan = |y: f32, mode| {
        compartment::compartment_plan(Rect::new(500.0, y, 920.0, 336.0), Some(work), mode, 84.0, 84.0, 120.0)
    };
    let p = plan(600.0, WindowMode::Normal);
    assert_eq!((p.kind, p.frame.y, p.frame.h, p.slab_h), (compartment::PlanKind::Grow, 600.0, 420.0, 336.0));
    let p = plan(700.0, WindowMode::Normal);
    assert_eq!((p.kind, p.frame.y), (compartment::PlanKind::GrowUp, 612.0));
    assert_eq!(compartment::close_frame(p.frame, 336.0, 700.0, 612.0).y, 700.0);
    let p = compartment::compartment_plan(work, Some(work), WindowMode::Maximized, 84.0, 84.0, 120.0);
    assert_eq!(p.slab_h, 948.0);
    let arranged = Rect::new(0.0, 0.0, 426.0, 216.0);
    let p = compartment::compartment_plan(arranged, Some(work), WindowMode::Arranged, 174.0, 174.0, 120.0);
    assert_eq!((p.slab_h, p.shown_h, p.paging), (42.0, 174.0, false), "the floor's exception");
}

#[test]
fn preview_edges_never_follow_the_window() {
    for n in [1u64, 2, 3, 5, 10, 24, 50, 100] {
        let e = preview_edge(n, (1920, 1032)).unwrap();
        assert!(e <= 2048 && (n as f64) * f64::from(e).powi(2) <= 8.0 * 1024.0 * 1024.0 + 1.0, "N={n}: {e}");
    }
    assert_eq!(preview_edge(101, (1920, 1032)), None);
}

// ---------------------------------------------------------------------------------------------
/// The same over a broad sweep that crosses the 24 px fresh-layout edge: a
/// remembered row count survives down to 20 px tiles and only a grid with 28 px tiles displaces
/// it, so a ±2 px jitter that straddles the edge changes nothing either.
#[test]
fn jitter_across_the_feasibility_edge_changes_nothing() {
    let widest = |size: f64| 3.56 * size;
    for w0 in (362..=2600).step_by(37).map(f64::from) {
        for h0 in (202..=1500).step_by(53).map(f64::from) {
            for n in [3u64, 7, 11, 24, 64, 65, 100] {
                for (dw, dh) in [(2.0, 0.0), (0.0, 2.0), (2.0, -2.0)] {
                    let mut memory = LayoutMemory::default();
                    let (o, a) = resolve(n, w0, h0, &mut memory);
                    let first_win = labels::title_size(w0, h0, 1.0, None, widest).win;
                    let first = (o, row_lengths(a), first_win);
                    let mut win = first_win;
                    for step in 1..=12 {
                        let d = if step % 2 == 1 { 1.0 } else { -1.0 };
                        let (w, h) = (w0 + d * dw, h0 + d * dh);
                        let (o, a) = resolve(n, w, h, &mut memory);
                        win = labels::title_size(w, h, 1.0, Some(win), widest).win;
                        assert_eq!((o, row_lengths(a), win), first, "{w0}×{h0} N={n} ({dw}, {dh}) step {step}");
                    }
                }
            }
        }
    }
}

// Fixtures shared with `js/layout.js`

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/layout_fixtures.json");

fn json_list<T>(items: &[T], f: impl FnMut(&T) -> String) -> String {
    format!("[{}]", items.iter().map(f).collect::<Vec<_>>().join(","))
}

fn px(r: PxRect) -> String {
    format!("[{},{},{},{}]", r.x, r.y, r.w, r.h)
}

fn fixtures() -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("\"schema\":{\"version\":1,\"generated_by\":\"crates/lighter-ui/tests/layout_tables.rs\",");
    out.push_str("\"doc\":\"See docs/UI_INTERNALS.md, 'Layout fixtures'. Logical px unless a key ends in _px. ");
    out.push_str("Orientation 'landscape'|'portrait'; order 'column-major'|'row-major'; band group -1 is Other.\"},\n");

    // Grids: fresh layouts at every size for N 1..=100.
    out.push_str("\"grids\":[\n");
    let mut lines = Vec::new();
    for &(w, h) in &SIZES {
        for n in 1..=100u64 {
            let (o, a) = fresh(n, w, h);
            let (rows, compact) = match a {
                Arrangement::Tiles(g) => (json_list(&g.row_lengths(), |v| v.to_string()), false),
                _ => ("null".to_owned(), true),
            };
            lines.push(format!(
                "{{\"w\":{w},\"h\":{h},\"n\":{n},\"orientation\":\"{}\",\"rows\":{rows},\"compact\":{compact}}}",
                o.as_str()
            ));
        }
    }
    out.push_str(&lines.join(",\n"));
    out.push_str("\n],\n");

    // Sequences: hysteresis along resize paths (memory carried between steps).
    out.push_str("\"sequences\":[\n");
    let paths: [(u64, &[(f64, f64)]); 6] = [
        (24, &[(920.0, 336.0), (700.0, 336.0), (520.0, 336.0), (700.0, 336.0), (920.0, 336.0)]),
        (11, &[(920.0, 336.0), (800.0, 900.0), (600.0, 700.0), (920.0, 336.0)]),
        (50, &[(360.0, 200.0), (200.0, 120.0), (220.0, 130.0), (260.0, 160.0), (360.0, 200.0)]),
        (6, &[(600.0, 600.0), (680.0, 600.0), (700.0, 600.0), (520.0, 600.0), (500.0, 600.0)]),
        (13, &[(920.0, 336.0), (921.0, 336.0), (1400.0, 336.0), (920.0, 336.0)]),
        (100, &[(1920.0, 1080.0), (1080.0, 1920.0), (1920.0, 1080.0)]),
    ];
    let mut lines = Vec::new();
    for (n, path) in paths {
        let mut memory = LayoutMemory::default();
        let steps: Vec<String> = path
            .iter()
            .map(|&(w, h)| {
                let (o, a) = resolve(n, w, h, &mut memory);
                let rows = row_lengths(a).map_or("null".to_owned(), |r| json_list(&r, |v| v.to_string()));
                format!("{{\"w\":{w},\"h\":{h},\"orientation\":\"{}\",\"rows\":{rows}}}", o.as_str())
            })
            .collect();
        lines.push(format!("{{\"n\":{n},\"steps\":[{}]}}", steps.join(",")));
    }
    out.push_str(&lines.join(",\n"));
    out.push_str("\n],\n");

    // Walks: one px-step resize sweeps across feasibility and compact edges, memory carried.
    out.push_str("\"walks\":[\n");
    let mut lines = Vec::new();
    for n in [3u64, 10, 24, 50, 64, 100] {
        for h in [80.0, 200.0, 336.0] {
            let mut memory = LayoutMemory::default();
            let widths: Vec<f64> = (120..=700).step_by(5).chain((120..=700).rev().step_by(4)).map(f64::from).collect();
            let steps = json_list(&widths, |&w| {
                let (o, a) = resolve(n, w, h, &mut memory);
                let rows = row_lengths(a).map_or("null".to_owned(), |r| json_list(&r, |v| v.to_string()));
                format!("[{w},\"{}\",{rows}]", o.as_str())
            });
            lines.push(format!("{{\"n\":{n},\"h\":{h},\"steps\":{steps}}}"));
        }
    }
    out.push_str(&lines.join(",\n"));
    out.push_str("\n],\n");

    // Tile rectangles in px at fractional scales.
    out.push_str("\"tiles\":[\n");
    let mut lines = Vec::new();
    for &(w, h) in &[(920.0f32, 336.0f32), (427.0, 672.0), (360.0, 200.0), (1920.0, 1080.0)] {
        for &s in &[1.0f32, 1.25, 1.5, 1.75] {
            let area = Rect::new(0.0, 0.0, w, h).to_px(s);
            for n in [2u64, 5, 11, 24] {
                let lw = f64::from(area.w) / f64::from(s);
                let lh = f64::from(area.h) / f64::from(s);
                if let Arrangement::Tiles(g) = fresh(n, lw, lh).1 {
                    let rects = tile_rects_px(&g, area);
                    lines.push(format!(
                        "{{\"w\":{w},\"h\":{h},\"s\":{s},\"n\":{n},\"area_px\":{},\"rects_px\":{}}}",
                        px(area),
                        json_list(&rects, |r| px(*r))
                    ));
                }
            }
        }
    }
    out.push_str(&lines.join(",\n"));
    out.push_str("\n],\n");

    // Mosaic geometry.
    out.push_str("\"mosaic\":[\n");
    let mut lines = Vec::new();
    for &(w, h) in &[
        (920, 336),
        (336, 920),
        (360, 200),
        (420, 900),
        (1920, 1080),
        (3440, 1440),
        (3840, 2160),
        (7680, 2160),
        (13, 7),
        (1, 1),
    ] {
        for &s in &[1.0, 1.5, 2.0, 3.0] {
            for count in [101u64, 1_000, 10_000, 77_777, 1_000_000] {
                for order in [FillOrder::ColumnMajor, FillOrder::RowMajor] {
                    let g = mosaic_geometry(PxRect::new(0, 0, w, h), count, s, order);
                    lines.push(format!(
                        "{{\"w_px\":{w},\"h_px\":{h},\"s\":{s},\"count\":{count},\"order\":\"{}\",\"pitch\":{},\"cell\":{},\"gutter\":{},\"minor\":{},\"major\":{},\"k\":{},\"squares\":{},\"origin_px\":[{},{}]}}",
                        order.as_str(), g.pitch, g.cell, g.gutter, g.minor, g.major, g.k, g.squares, g.origin.0, g.origin.1
                    ));
                }
            }
        }
    }
    out.push_str(&lines.join(",\n"));
    out.push_str("\n],\n");

    // Bands.
    out.push_str("\"bands\":[\n");
    let mut lines = Vec::new();
    let sets: [Vec<(u8, u64)>; 4] = [
        vec![(0, 500), (1, 100)],
        vec![(0, 40_000), (1, 9_000), (2, 300), (3, 2_000), (4, 15), (5, 1), (6, 700)],
        (0..100u8).map(|g| (g, 100 + u64::from(g))).collect(),
        (0..100u8).map(|g| (g, 1 + (u64::from(g) * 7919) % 997)).collect(),
    ];
    for &(w, h) in &[(920, 336), (360, 200), (420, 900), (720, 400), (3840, 2160), (13, 7), (3, 500), (1, 1)] {
        for &s in &[1.0, 2.0] {
            for set in &sets {
                let inputs: Vec<BandInput> = set.iter().map(|&(group, count)| BandInput { group, count }).collect();
                let o = Orientation::next(None, f64::from(w), f64::from(h));
                let out_bands = bands(&inputs, PxRect::new(0, 0, w, h), s, o);
                let id = |g: u8| if g == OTHER_GROUP { -1 } else { i32::from(g) };
                lines.push(format!(
                    "{{\"w_px\":{w},\"h_px\":{h},\"s\":{s},\"orientation\":\"{}\",\"groups\":{},\"bands\":{}}}",
                    o.as_str(),
                    json_list(set, |&(g, c)| format!("[{g},{c}]")),
                    json_list(&out_bands, |b| format!("[{},{},{}]", id(b.group), b.count, px(b.rect)))
                ));
            }
        }
    }
    out.push_str(&lines.join(",\n"));
    out.push_str("\n],\n");

    // Scalar rules.
    let mut scalars = Vec::new();
    for &(w, h) in &SIZES {
        let (rx, ry) = labels::field_radii(w, h);
        let t1 = labels::title_win(w.min(h), None);
        scalars.push(format!(
            "{{\"w\":{w},\"h\":{h},\"field_r\":[{rx},{ry}],\"title_win\":{t1},\"halftone_pitch\":{}}}",
            labels::halftone_pitch(w, h)
        ));
    }
    let _ = write!(out, "\"slabs\":[\n{}\n],\n", scalars.join(",\n"));
    let mut text = Vec::new();
    for &t in &TEXT_SCALES {
        for base in [11.0, 14.0, 15.0, 16.0, 44.0] {
            let size = labels::text_size(base, t);
            text.push(format!("{{\"base\":{base},\"t\":{t},\"size\":{size},\"line_box\":{}}}", labels::line_box(size)));
        }
    }
    let _ = write!(out, "\"text\":[\n{}\n],\n", text.join(",\n"));
    let hair = json_list(&SCALES, |&s| format!("{{\"s\":{s},\"px\":{}}}", labels::hairline_px(s)));
    let _ = writeln!(out, "\"hairline\":{hair},");
    let mut prev = Vec::new();
    for work in [
        (1366u32, 720u32),
        (1280, 752),
        (1920, 1032),
        (3840, 2112),
        (1080, 1872),
        (7680, 4272),
        (390, 844),
        (120, 80),
        (40, 30),
        (0, 0),
    ] {
        for n in [1u64, 2, 3, 5, 10, 24, 50, 100, 101] {
            let e = preview_edge(n, work).map_or("null".to_owned(), |e| e.to_string());
            prev.push(format!("{{\"work_px\":[{},{}],\"n\":{n},\"e\":{e}}}", work.0, work.1));
        }
    }
    let _ = write!(out, "\"preview\":[\n{}\n],\n", prev.join(",\n"));

    // Label forms from measured widths (logical px).
    let _ = writeln!(out, "\"labels\":{},", label_fixtures());
    let _ = writeln!(out, "\"title\":{},", title_fixtures());
    let _ = writeln!(out, "\"hits\":{},", hit_fixtures());
    let _ = writeln!(out, "\"truncate\":{},", truncate_fixtures());
    let _ = writeln!(out, "\"compartment\":{}", compartment_fixtures());
    out.push_str("}\n");
    out
}

fn num(v: f64) -> String {
    assert!(v.is_finite(), "fixtures hold finite numbers only");
    format!("{v}")
}

fn opt<T>(v: Option<T>, f: impl Fn(T) -> String) -> String {
    v.map_or("null".to_owned(), f)
}

/// Text scales of the fixtures: the zoom steps and the scales, plus values
/// outside 1-3 that the formulas clamp.
const FIXTURE_T: [f64; 10] = [0.5, 1.0, 1.15, 1.3, 1.5, 1.75, 2.0, 2.25, 3.0, 4.0];

fn full_form_index(f: FullLabelForm) -> String {
    f.index().to_string()
}

fn band_form_index(f: BandLabelForm) -> String {
    (f as u8).to_string()
}

fn label_fixtures() -> String {
    let mut out = String::from("{\n");
    // Line metrics: baselines, second line and the one- and two-line block heights.
    let mut lines = Vec::new();
    for &t in &FIXTURE_T {
        for cap in [10.9, 10.2, 13.0625] {
            let (line, block) = labels::label_block_heights(t, cap);
            lines.push(format!(
                "{{\"t\":{},\"cap\":{},\"baseline\":{},\"second\":{},\"line\":{},\"block\":{}}}",
                num(t),
                num(cap),
                num(labels::label_baseline(t)),
                num(labels::second_line_gap(t)),
                num(line),
                num(block)
            ));
        }
    }
    let _ = write!(out, "\"lines\":[\n{}\n],\n", lines.join(",\n"));

    // Full labels (N ≤ 2): every current form and starting form, then with chrome hand-off.
    let mut full = Vec::new();
    for t in [1.0, 2.25] {
        let (line, block) = labels::label_block_heights(t, 10.9 + 3.6 * (t - 1.0));
        let k = labels::text_size(15.0, t) / 15.0;
        for (w, h) in [
            (452.0, 336.0),
            (353.0, 336.0),
            (341.5, 336.0),
            (300.0, 336.0),
            (200.0, 336.0),
            (145.0, 336.0),
            (141.0, 336.0),
            (100.0, 336.0),
            (73.9, 336.0),
            (60.0, 336.0),
            (452.0, 61.0),
            (452.0, 60.5),
            (452.0, 50.0),
            (452.0, 43.0),
            (452.0, 42.0),
            (700.0, 90.0),
        ] {
            let m = FullLabelMetrics {
                w,
                h,
                name: 110.25 * k,
                name10: 80.5 * k,
                sizes: 135.1 * k,
                after: 51.3 * k,
                pct: 34.2 * k,
                gap: 16.8 * k,
                line,
                block,
            };
            let metrics = format!(
                "\"w\":{},\"h\":{},\"name\":{},\"name10\":{},\"sizes\":{},\"after\":{},\"pct\":{},\"gap\":{},\"line\":{},\"block\":{}",
                num(m.w),
                num(m.h),
                num(m.name),
                num(m.name10),
                num(m.sizes),
                num(m.after),
                num(m.pct),
                num(m.gap),
                num(m.line),
                num(m.block)
            );
            let currents: Vec<Option<FullLabelForm>> =
                std::iter::once(None).chain(FullLabelForm::ALL.into_iter().map(Some)).collect();
            let mut cases = Vec::new();
            let mut clear = Vec::new();
            for &current in &currents {
                for from in [FullLabelForm::OneLine, FullLabelForm::TwoLines, FullLabelForm::Status] {
                    let form = labels::full_label_form(&m, current, from);
                    cases.push(format!(
                        "[{},{},{}]",
                        opt(current, full_form_index),
                        full_form_index(from),
                        full_form_index(form)
                    ));
                }
                for blocked in [
                    &[][..],
                    &[FullLabelForm::OneLine][..],
                    &[FullLabelForm::OneLine, FullLabelForm::TwoLines, FullLabelForm::After][..],
                ] {
                    let form = labels::full_label_form_clear(&m, current, |f| blocked.contains(&f));
                    clear.push(format!(
                        "[{},{},{}]",
                        opt(current, full_form_index),
                        json_list(blocked, |&f| full_form_index(f)),
                        full_form_index(form)
                    ));
                }
            }
            full.push(format!("{{{metrics},\"cases\":[{}],\"clear\":[{}]}}", cases.join(","), clear.join(",")));
        }
    }
    let _ = write!(out, "\"full\":[\n{}\n],\n", full.join(",\n"));

    // Band labels (GROUPED); `second` is the band's percentage or the slot's `sizes  pct`.
    let mut band = Vec::new();
    for t in [1.0, 1.5] {
        let (baseline, second_gap, cap) = (labels::label_baseline(t), labels::second_line_gap(t), 10.9 * t.sqrt());
        for (w, h) in [
            (240.0, 336.0),
            (230.0, 336.0),
            (200.0, 336.0),
            (130.0, 336.0),
            (120.0, 336.0),
            (89.0, 336.0),
            (200.0, 66.0),
            (200.0, 64.0),
            (200.0, 30.0),
            (200.0, 29.0),
            (60.0, 100.0),
        ] {
            for second in [34.2, 190.6] {
                let m = BandLabelWidths { title: 75.4, pct: 34.2, second, gap: 16.8 };
                let metrics = format!(
                    "\"w\":{},\"h\":{},\"title\":75.4,\"pct\":34.2,\"second\":{},\"gap\":16.8,\"baseline\":{},\"second_gap\":{},\"cap\":{}",
                    num(w),
                    num(h),
                    num(second),
                    num(baseline),
                    num(second_gap),
                    num(cap)
                );
                let mut cases = Vec::new();
                let mut clear = Vec::new();
                for prev in
                    [None, Some(BandLabelForm::TwoLines), Some(BandLabelForm::OneLine), Some(BandLabelForm::Hidden)]
                {
                    for from in [BandLabelForm::TwoLines, BandLabelForm::OneLine] {
                        let f = labels::band_label_form(w, h, &m, baseline, second_gap, cap, prev, from);
                        cases.push(format!(
                            "[{},{},{}]",
                            opt(prev, band_form_index),
                            band_form_index(from),
                            band_form_index(f)
                        ));
                    }
                    for blocked in
                        [&[BandLabelForm::TwoLines][..], &[BandLabelForm::TwoLines, BandLabelForm::OneLine][..]]
                    {
                        let f = labels::band_label_form_clear(w, h, &m, baseline, second_gap, cap, prev, |f| {
                            blocked.contains(&f)
                        });
                        clear.push(format!(
                            "[{},{},{}]",
                            opt(prev, band_form_index),
                            json_list(blocked, |&f| band_form_index(f)),
                            band_form_index(f)
                        ));
                    }
                }
                band.push(format!("{{{metrics},\"cases\":[{}],\"clear\":[{}]}}", cases.join(","), clear.join(",")));
            }
        }
    }
    let _ = write!(out, "\"band\":[\n{}\n],\n", band.join(",\n"));

    // Percent labels: one decision per layout from the smallest tile.
    let mut percent = Vec::new();
    for (baseline, cap) in [(22.0, 10.2), (24.5, 12.75)] {
        for min_w in [53.0, 53.9, 54.14, 55.0, 61.9, 62.14, 63.0] {
            for min_h in [41.1, 41.2, 42.0, 49.2, 49.3, 52.0] {
                for prev in [None, Some(true), Some(false)] {
                    let fit = labels::percent_labels_fit(min_w, min_h, 42.14, baseline, cap, prev);
                    percent.push(format!(
                        "{{\"min_w\":{},\"min_h\":{},\"error_w\":42.14,\"baseline\":{},\"cap\":{},\"previous\":{},\"fit\":{fit}}}",
                        num(min_w),
                        num(min_h),
                        num(baseline),
                        num(cap),
                        opt(prev, |p| p.to_string())
                    ));
                }
            }
        }
    }
    let _ = write!(out, "\"percent\":[\n{}\n],\n", percent.join(",\n"));

    // The bottom-left slot: aggregate, hovered file and message forms.
    let mut slot = Vec::new();
    let occupants = [
        labels::SlotWidths { title: 120.5, sizes: 150.2, pct: 34.2, gap: 16.8 },
        labels::SlotWidths { title: 260.0, sizes: 150.2, pct: 34.2, gap: 16.8 },
        labels::SlotWidths { title: 120.5, sizes: 0.0, pct: 34.2, gap: 16.8 },
        labels::SlotWidths { title: 120.5, sizes: 150.2, pct: 0.0, gap: 16.8 },
        labels::SlotWidths { title: 180.0, sizes: 0.0, pct: 0.0, gap: 16.8 },
        labels::SlotWidths { title: 0.0, sizes: 0.0, pct: 0.0, gap: 16.8 },
    ];
    let slot_forms = [
        None,
        Some((BandLabelForm::TwoLines, false)),
        Some((BandLabelForm::TwoLines, true)),
        Some((BandLabelForm::OneLine, false)),
        Some((BandLabelForm::OneLine, true)),
        Some((BandLabelForm::Hidden, false)),
    ];
    let pair = |(f, short): (BandLabelForm, bool)| format!("[{},{short}]", band_form_index(f));
    let blocks: [&[(BandLabelForm, bool)]; 3] = [
        &[],
        &[(BandLabelForm::TwoLines, false)],
        &[(BandLabelForm::TwoLines, false), (BandLabelForm::TwoLines, true)],
    ];
    for m in &occupants {
        for (w, h) in [
            (920.0, 336.0),
            (260.0, 336.0),
            (230.0, 336.0),
            (226.0, 336.0),
            (196.0, 336.0),
            (170.0, 336.0),
            (150.0, 336.0),
            (920.0, 64.0),
            (920.0, 43.0),
            (920.0, 42.0),
            (920.0, 29.0),
        ] {
            let mut cases = Vec::new();
            for &current in &slot_forms {
                for blocked in blocks {
                    let (form, short) =
                        labels::slot_form(w, h, m, 22.0, 18.0, 10.9, 43.0, current, |f, s| blocked.contains(&(f, s)));
                    cases.push(format!(
                        "[{},{},{},{short}]",
                        opt(current, pair),
                        json_list(blocked, |&p| pair(p)),
                        band_form_index(form)
                    ));
                }
            }
            slot.push(format!(
                "{{\"w\":{},\"h\":{},\"title\":{},\"sizes\":{},\"pct\":{},\"gap\":{},\"baseline\":22,\"second_gap\":18,\"cap\":10.9,\"line\":43,\"cases\":[{}]}}",
                num(w),
                num(h),
                num(m.title),
                num(m.sizes),
                num(m.pct),
                num(m.gap),
                cases.join(",")
            ));
        }
    }
    let _ = write!(out, "\"slot\":[\n{}\n],\n", slot.join(",\n"));

    // Chrome zones.
    let mut zones = Vec::new();
    for w in [920.0f32, 360.0, 100.0] {
        for touch in [false, true] {
            let z = labels::chrome_zones(w, touch);
            zones.push(format!(
                "{{\"w\":{w},\"touch\":{touch},\"zones\":{}}}",
                json_list(&z, |r| format!("[{},{},{},{}]", r.x, r.y, r.w, r.h))
            ));
        }
    }
    let _ = write!(out, "\"chrome\":[\n{}\n]\n", zones.join(",\n"));
    out.push('}');
    out
}

/// "Lighter"/"Release" measured as `c·size` (Inter 600 is close to linear in size).
fn title_fixtures() -> String {
    let mut sizes = Vec::new();
    for &(w, h) in &[
        (920.0, 336.0),
        (360.0, 200.0),
        (240.0, 336.0),
        (200.0, 120.0),
        (150.0, 336.0),
        (1920.0, 1080.0),
        (420.0, 900.0),
        (7680.0, 4320.0),
    ] {
        for &t in &FIXTURE_T {
            for c in [3.2, 3.56, 4.1] {
                let ts = labels::title_size(w, h, t, None, |sz| c * sz);
                sizes.push(format!(
                    "{{\"w\":{},\"h\":{},\"t\":{},\"c\":{},\"win\":{},\"size\":{}}}",
                    num(w),
                    num(h),
                    num(t),
                    num(c),
                    ts.win,
                    opt(ts.size, num)
                ));
            }
        }
    }
    // Hysteresis: S walks up and down through every step.
    let mut walk = Vec::new();
    let mut win = None;
    let path: Vec<f64> = (100..=760)
        .step_by(7)
        .chain((100..=760).rev().step_by(5))
        .chain((280..=300).cycle().step_by(3).take(30))
        .map(f64::from)
        .collect();
    for s in path {
        let w = labels::title_win(s, win);
        walk.push(format!("[{},{w}]", num(s)));
        win = Some(w);
    }
    let baselines = json_list(&[32.0, 36.0, 40.0, 44.0, 48.0, 52.0, 56.0, 60.0, 76.0, 88.0], |&sz| {
        let (title, hint) = labels::title_baselines(sz);
        format!("[{},{},{}]", num(sz), num(title), num(hint))
    });
    format!("{{\"sizes\":[\n{}\n],\n\"walk\":[{}],\n\"baselines\":{baselines}}}", sizes.join(",\n"), walk.join(","))
}

fn hit_fixtures() -> String {
    use lighter_ui::layout::NavDir;
    use lighter_ui::layout::grid::neighbor;
    let mut tiles = Vec::new();
    for &(w, h, n) in
        &[(1381, 505, 11u64), (920, 336, 24), (427, 672, 13), (561, 337, 100), (360, 200, 3), (1600, 900, 37)]
    {
        let Arrangement::Tiles(g) = fresh(n, f64::from(w), f64::from(h)).1 else { panic!("tiles at {w}×{h}") };
        let area = PxRect::new(0, 0, w, h);
        let rects = tile_rects_px(&g, area);
        let mut points: Vec<(f64, f64)> = vec![
            (-0.5, 0.0),
            (0.0, -0.5),
            (f64::from(w), 0.0),
            (0.0, f64::from(h)),
            (f64::from(w) - 0.5, f64::from(h) - 0.5),
        ];
        for r in &rects {
            let (x, y, rx, by) = (f64::from(r.x), f64::from(r.y), f64::from(r.right()), f64::from(r.bottom()));
            points.extend([
                (x, y),
                (rx - 0.5, by - 0.5),
                (x + f64::from(r.w) / 2.0, y + f64::from(r.h) / 2.0),
                (rx - 1e-7, y),
            ]);
        }
        let hits = json_list(&points, |&(x, y)| {
            let i = lighter_ui::layout::tile_at(&g, area, x, y).map_or(-1, i64::from);
            format!("[{},{},{i}]", num(x), num(y))
        });
        let nav = json_list(&(0..g.n).collect::<Vec<_>>(), |&i| {
            let d = |dir| neighbor(&g, i, dir);
            format!("[{i},{},{},{},{}]", d(NavDir::Left), d(NavDir::Right), d(NavDir::Up), d(NavDir::Down))
        });
        tiles.push(format!(
            "{{\"n\":{n},\"rows\":{},\"w_px\":{w},\"h_px\":{h},\"points\":{hits},\"neighbors\":{nav}}}",
            g.rows
        ));
    }
    let mut squares = Vec::new();
    for &(w, h, count, s) in &[
        (920, 336, 101u64, 1.0),
        (600, 336, 4_321, 1.0),
        (336, 920, 1_000_000, 1.0),
        (3840, 2160, 1_000_000, 1.5),
        (13, 7, 50, 2.0),
    ] {
        for order in [FillOrder::ColumnMajor, FillOrder::RowMajor] {
            let geo = mosaic_geometry(PxRect::new(0, 0, w, h), count, s, order);
            let mut points: Vec<(f64, f64)> = vec![(0.0, 0.0), (-1.0, 5.0), (f64::from(w) - 0.5, f64::from(h) - 0.5)];
            let ranks: Vec<u32> = [0, 1, geo.minor, geo.squares / 2, geo.squares.saturating_sub(1)]
                .into_iter()
                .filter(|&r| r < geo.squares)
                .collect();
            for &r in &ranks {
                let rect = geo.bounds(r);
                let (x, y) = (f64::from(rect.x), f64::from(rect.y));
                points.extend([
                    (x, y),
                    (f64::from(rect.right()) - 0.5, f64::from(rect.bottom()) - 0.5),
                    (f64::from(rect.right()), y),
                ]);
            }
            let hits = json_list(&points, |&(x, y)| {
                format!("[{},{},{}]", num(x), num(y), geo.square_at(x, y).map_or(-1, i64::from))
            });
            let origins = json_list(&ranks, |&r| {
                let (x, y) = geo.square_origin(r);
                format!("[{r},{x},{y}]")
            });
            squares.push(format!(
                "{{\"w_px\":{w},\"h_px\":{h},\"count\":{count},\"s\":{s},\"order\":\"{}\",\"points\":{hits},\"origins\":{origins}}}",
                order.as_str()
            ));
        }
    }
    format!("{{\"tiles\":[\n{}\n],\n\"squares\":[\n{}\n]}}", tiles.join(",\n"), squares.join(",\n"))
}

/// Widths are the sum of `cp % 7 + 4` over the code points, a stand-in for shaped text.
fn fake_width(s: &str) -> f32 {
    s.chars().map(|c| (u32::from(c) % 7 + 4) as f32).sum()
}

fn truncate_fixtures() -> String {
    let names = [
        "studio_hero_final_v2.png",
        "hero_a.png",
        "a.png",
        "README",
        "x.verylongextension",
        "名前の長いファイル名.jpeg",
        "emoji_\u{1F600}_file_name.png",
        "archive.tar.gz",
    ];
    let mut chars = Vec::new();
    let mut fit = Vec::new();
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    for name in names {
        for keep in [0usize, 1, 3, 5, 9, 10, 12, 20, 40] {
            chars.push(format!(
                "[{},{keep},{}]",
                quote(name),
                quote(&lighter_ui::layout::truncate_middle_chars(name, keep))
            ));
        }
        for max in [0.0f32, 3.0, 6.0, 10.0, 25.0, 40.0, 60.0, 100.0, 1000.0] {
            let t = lighter_ui::layout::truncate_middle(name, max, fake_width);
            fit.push(format!("[{},{max},{}]", quote(name), quote(&t)));
        }
    }
    format!("{{\"chars\":[\n{}\n],\n\"fit\":[\n{}\n]}}", chars.join(",\n"), fit.join(",\n"))
}

fn compartment_fixtures() -> String {
    use compartment::{ParamWidths, Rung, Scope, ScopeWidths, TabsForm};
    let mut out = String::from("{\n");
    let floors = json_list(&FIXTURE_T, |&t| format!("[{},{}]", num(t), num(compartment::slab_floor(t))));
    let _ = writeln!(out, "\"slab_floor\":{floors},");
    let mut heights = Vec::new();
    for &t in &FIXTURE_T {
        for rows in 1..=3u32 {
            for flag in [false, true] {
                let session = compartment::session_height(t, flag, rows);
                heights.push(format!(
                    "{{\"t\":{},\"rows\":{rows},\"own_line\":{flag},\"session\":{},\"global\":{},\"filter\":{}}}",
                    num(t),
                    num(session),
                    num(compartment::global_height(t, flag, rows)),
                    num(compartment::filter_height(t, flag, session))
                ));
            }
        }
    }
    let _ = write!(out, "\"heights\":[\n{}\n],\n", heights.join(",\n"));

    let p = |label: f64, value: f64, strip: Option<f64>| ParamWidths { label, value, strip };
    let scopes = [
        // Images session (render 09): INTENSITY strip, MAX SIZE, FORMAT cycling 7, METADATA.
        ScopeWidths {
            scope: Scope::Session,
            header: 210.7,
            apply: None,
            params: vec![p(68.4, 76.1, Some(262.3)), p(58.2, 38.9, None), p(52.6, 45.3, None), p(68.4, 38.9, None)],
        },
        // The same with `Apply · 4,210 files`.
        ScopeWidths {
            scope: Scope::Session,
            header: 210.7,
            apply: Some(118.6),
            params: vec![p(68.4, 76.1, Some(262.3)), p(58.2, 38.9, None), p(52.6, 45.3, None), p(68.4, 38.9, None)],
        },
        // Video session: eight params, OUTPUT strip.
        ScopeWidths {
            scope: Scope::Session,
            header: 196.2,
            apply: None,
            params: vec![
                p(68.4, 76.1, None),
                p(58.2, 38.9, None),
                p(52.6, 70.2, Some(142.8)),
                p(68.4, 38.9, None),
                p(41.0, 58.3, None),
                p(26.1, 22.4, None),
                p(66.9, 38.9, None),
                p(43.5, 58.0, None),
            ],
        },
        // FILE scope: no strips, a long header.
        ScopeWidths {
            scope: Scope::File,
            header: 302.9,
            apply: None,
            params: vec![p(68.4, 76.1, None), p(58.2, 38.9, None), p(52.6, 45.3, None)],
        },
        // Global defaults: two strips, Apply on the header line.
        ScopeWidths {
            scope: Scope::Global,
            header: 180.4,
            apply: Some(118.6),
            params: vec![
                p(68.4, 76.1, Some(262.3)),
                p(58.2, 38.9, None),
                p(52.6, 70.2, Some(142.8)),
                p(68.4, 38.9, None),
            ],
        },
        // Filter scope over a session with no params.
        ScopeWidths { scope: Scope::Filter, header: 240.0, apply: None, params: Vec::new() },
    ];
    let scope_name = |s: Scope| match s {
        Scope::Session => "session",
        Scope::File => "file",
        Scope::Filter => "filter",
        Scope::Global => "global",
    };
    let scope_json = json_list(&scopes, |s| {
        format!(
            "{{\"scope\":\"{}\",\"header\":{},\"apply\":{},\"params\":{}}}",
            scope_name(s.scope),
            num(s.header),
            opt(s.apply, num),
            json_list(&s.params, |p| format!(
                "{{\"label\":{},\"value\":{},\"strip\":{}}}",
                num(p.label),
                num(p.value),
                opt(p.strip, num)
            ))
        )
    });
    let _ = writeln!(out, "\"scopes\":{scope_json},");
    let rung_str = |r: Rung| (r as u8).to_string();
    let mut rungs = Vec::new();
    for (i, s) in scopes.iter().enumerate() {
        let mut current = None;
        let sweep: Vec<f64> = (-10..=1900)
            .rev()
            .step_by(37)
            .chain((-10..=1900).step_by(29))
            .map(f64::from)
            .chain([826.0, 825.9, 834.0, 833.9, 571.0, 320.0, 240.0])
            .collect();
        for (k, wc) in sweep.into_iter().enumerate() {
            // Every third step starts fresh; the rest carry the shown rung (hysteresis).
            let cur = if k % 3 == 0 { None } else { current };
            let r = compartment::rung_layout(s, wc, cur);
            current = Some(r.rung);
            rungs.push(format!(
                "{{\"scope\":{i},\"wc\":{},\"current\":{},\"rung\":{},\"rows\":{},\"strips\":{},\"width\":{},\"measure\":{}}}",
                num(wc),
                opt(cur, rung_str),
                rung_str(r.rung),
                json_list(&r.rows, |x| format!("[{},{}]", x.start, x.end)),
                json_list(&r.strips, |b| b.to_string()),
                num(r.width),
                num(r.measure)
            ));
        }
    }
    // Probes at every rung's own width: exactly at it, just inside and outside, and at the 8 px
    // a less compressed rung needs to return.
    for (i, s) in scopes.iter().enumerate() {
        let mut widths: Vec<f64> = (-10..=1900)
            .map(|wc| compartment::rung_layout(s, f64::from(wc), None))
            .filter(|r| r.rung != Rung::R6)
            .map(|r| r.width)
            .collect();
        widths.sort_by(f64::total_cmp);
        widths.dedup();
        for w in widths {
            for d in [-0.5, 0.0, 0.5, 7.5, 8.0, 8.5] {
                for cur in [None, Some(Rung::R6), Some(compartment::rung_layout(s, w, None).rung)] {
                    let wc = w + d;
                    let r = compartment::rung_layout(s, wc, cur);
                    rungs.push(format!(
                        "{{\"scope\":{i},\"wc\":{},\"current\":{},\"rung\":{},\"rows\":{},\"strips\":{},\"width\":{},\"measure\":{}}}",
                        num(wc),
                        opt(cur, rung_str),
                        rung_str(r.rung),
                        json_list(&r.rows, |x| format!("[{},{}]", x.start, x.end)),
                        json_list(&r.strips, |b| b.to_string()),
                        num(r.width),
                        num(r.measure)
                    ));
                }
            }
        }
    }
    let _ = write!(out, "\"rungs\":[\n{}\n],\n", rungs.join(",\n"));
    let tabs = [18.2, 48.9, 34.1, 38.6, 39.3, 31.0, 32.4];
    let form_str = |f: TabsForm| (f as u8).to_string();
    let mut tab_rows = Vec::new();
    for active in [0usize, 3, 6] {
        let mut current = None;
        let sweep: Vec<f64> = (0..=700).rev().step_by(9).chain((0..=700).step_by(11)).map(f64::from).collect();
        for (k, wc) in sweep.into_iter().enumerate() {
            let cur = if k % 4 == 0 { None } else { current };
            let l = compartment::tabs_layout(180.4, &tabs, active, wc, 24.6, cur);
            current = Some(l.form);
            tab_rows.push(format!(
                "{{\"active\":{active},\"wc\":{},\"current\":{},\"form\":{},\"shown\":{},\"hidden\":{}}}",
                num(wc),
                opt(cur, form_str),
                form_str(l.form),
                json_list(&l.shown, |i| i.to_string()),
                l.hidden
            ));
        }
    }
    // Probes at the beside and own-line thresholds and 8 px past them.
    let total = tabs.iter().sum::<f64>() + 20.0 * (tabs.len() - 1) as f64;
    for edge in [180.4 + 45.0 + total, total] {
        for d in [-0.5, 0.0, 0.5, 7.5, 8.0, 8.5] {
            for cur in [None, Some(TabsForm::Paged), Some(TabsForm::OwnLine)] {
                let wc = edge + d;
                let l = compartment::tabs_layout(180.4, &tabs, 3, wc, 24.6, cur);
                tab_rows.push(format!(
                    "{{\"active\":3,\"wc\":{},\"current\":{},\"form\":{},\"shown\":{},\"hidden\":{}}}",
                    num(wc),
                    opt(cur, form_str),
                    form_str(l.form),
                    json_list(&l.shown, |i| i.to_string()),
                    l.hidden
                ));
            }
        }
    }
    let _ = write!(
        out,
        "\"tabs\":{{\"header\":180.4,\"more\":24.6,\"widths\":{},\"cases\":[\n{}\n]}}\n",
        json_list(&tabs, |&w| num(w)),
        tab_rows.join(",\n")
    );
    out.push('}');
    out
}

#[test]
fn fixtures_are_current() {
    let fresh_json = fixtures();
    if std::env::var_os("LIGHTER_UPDATE_FIXTURES").is_some() {
        std::fs::create_dir_all(std::path::Path::new(FIXTURE).parent().unwrap()).unwrap();
        std::fs::write(FIXTURE, &fresh_json).unwrap();
        return;
    }
    let on_disk = std::fs::read_to_string(FIXTURE).unwrap_or_default().replace("\r\n", "\n");
    assert!(
        on_disk == fresh_json,
        "{FIXTURE} is stale; regenerate with LIGHTER_UPDATE_FIXTURES=1 cargo test -p lighter-ui --test layout_tables"
    );
}
