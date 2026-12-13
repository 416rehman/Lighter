//! Live CPU rendering: exercise images, both split-loupe samplers, incremental cell
//! reduction, damage, multiple paint threads, and GPU agreement when available.
use std::sync::Arc;
use std::time::Instant;

use lighter_ui::backend::Preview;
use lighter_ui::cells::{Cell, CellMirror, CellState, CellUpdate};
use lighter_ui::layout::Rect;
use lighter_ui::preview::PreviewUpload;
use lighter_ui::raster::Raster;
use lighter_ui::render::{GpuContext, OFFSCREEN_FORMAT, Offscreen, Renderer};
use lighter_ui::scene::{
    DevelopParams, ImageParams, Layer, MOSAIC_ROW_MAJOR, MosaicBand, MosaicDraw, Scene, WindowShape,
};
use lighter_ui::theme::color;

fn preview_upload() -> PreviewUpload {
    PreviewUpload { x: 0, y: 0, w: 64, h: 64, data: (0..4096).map(|i| ((i % 64) * 3 + i / 64) as u8).collect() }
}

fn developing(w: u32, h: u32, front: f32, time: f32) -> Scene {
    let mut scene = Scene::new();
    scene.begin((w, h), 1.0, time, WindowShape::Os);
    let image = ImageParams { uv_px: [0.5, 0.5, 63.5, 63.5], veil: 0.45, curve: 0.15, pulse: 0.0 };
    let r = Rect::new(0.0, 0.0, w as f32, h as f32);
    if front >= 1.0 {
        scene.image(Layer::Surface, r, image, 1.0);
    } else {
        let params = DevelopParams { image: Some(image), front, structure: 0.5, pitch: 6.0, seed: 3.0, still: false };
        scene.develop(Layer::Surface, r, params, color::PRIMARY_INK);
    }
    scene
}

fn sweeping(time: f32, scale: f32) -> Scene {
    let mut scene = Scene::new();
    scene.begin(((512. * scale) as u32, (128. * scale) as u32), scale, time, WindowShape::Os);
    for (i, color) in [color::CANVAS_BASE, color::ACTIVE_FRONTIER].into_iter().enumerate() {
        let tile = Rect::new(160. * i as f32, 0., 160., 128.);
        scene.rect(Layer::Surface, tile, color, 0.);
        scene.activity(Layer::Content, tile, i as u32, 1.);
    }
    scene.activity(Layer::Content, Rect::new(320., 0., 24., 128.), 2, 1.);
    scene
}

#[test]
fn activity_moves_without_progress_on_dark_and_light_tiles() {
    let mut r = raster(2);
    let first = sweeping(0.4, 1.);
    assert_eq!(first.layer(Layer::Content).len(), 2, "skip small cells");
    r.draw(&first).unwrap();
    let before = r.frame().pixels.clone();
    r.draw(&sweeping(0.4, 1.)).unwrap();
    assert_eq!(r.stats.damaged_px, 0, "a paused phase stays put");
    r.draw(&sweeping(1.6, 1.)).unwrap();
    let mut changed = [0; 2];
    for (i, (&a, &b)) in before.iter().zip(&r.frame().pixels).enumerate() {
        let x = i % 512;
        if x >= 320 {
            assert_eq!(a, b, "unrelated tiles stay still");
            continue;
        }
        let (a, b) = (a as u8, b as u8);
        assert!(a.abs_diff(b) <= 46, "no full-tile flash");
        changed[x / 160] += usize::from(a.abs_diff(b) > 12);
    }
    assert!(changed.iter().all(|&n| n > 150), "visible dots on both surfaces: {changed:?}");
}

fn mosaic(n: u32, identity: bool, time: f32) -> Scene {
    mosaic_at(n, identity, time, 512, 512, 4)
}

fn mosaic_at(n: u32, identity: bool, time: f32, w: u32, h: u32, pitch: u32) -> Scene {
    let mut scene = Scene::new();
    scene.begin((w, h), 1.0, time, WindowShape::Os);
    let cols = w / pitch;
    let total = cols * (h / pitch);
    let band = MosaicBand {
        grid: [0.0, 0.0, pitch as f32, (pitch - 1) as f32],
        clip: [0.0, 0.0, w as f32, h as f32],
        tint: [0.16, 0.17, 0.19, 1.0],
        layout: [MOSAIC_ROW_MAJOR | cols, 0, total, n.div_ceil(total)],
        files: [0, n, 0, u32::from(identity)],
    };
    scene.set_mosaic(MosaicDraw { bands: vec![band], total_squares: total, time, alpha: 1.0 });
    scene
}

fn uneven(order: u32) -> Scene {
    let mut scene = mosaic_at(17, true, 0.4, 353, 193, 58);
    let md = scene.mosaic.as_mut().unwrap();
    md.total_squares = 17;
    md.bands[0].layout = [order | 5, 0, 17, 1];
    scene
}

#[test]
fn uneven_lines_cover_every_pixel_in_both_orders() {
    let mut cells = CellMirror::new();
    cells.resize(17);
    for order in [MOSAIC_ROW_MAJOR, 0] {
        let mut r = raster(4);
        let mut scene = uneven(order);
        scene.rect(Layer::Surface, Rect::new(0.0, 0.0, 353.0, 193.0), color::PRIMARY_INK, 0.0);
        r.draw_session(&scene, &mut cells, (0, &[]), false);
        let frame = r.frame();
        assert!(frame.pixels.iter().all(|&c| matches!(c, 0xff111112 | 0xff262628)));
        assert_eq!(frame.pixels.last(), Some(&0xff111112));
        for i in 0..17 {
            cells.apply(CellUpdate { index: i, packed: Cell::pack(0, CellState::Active, false, 0, 14, 0).0 });
            r.draw_session(&scene, &mut cells, (0, &[]), false);
            let mut fresh = raster(1);
            fresh.draw_session(&scene, &mut cells, (0, &[]), false);
            assert_eq!(r.frame(), fresh.frame());
        }
        cells.replace(&[0u32; 17]);
    }
}

fn split(images: &[Preview; 2], x: f32, nearest: bool) -> Scene {
    let mut scene = Scene::new();
    scene.begin((800, 301), 1.0, 0.0, WindowShape::Os);
    for (i, image) in images.iter().enumerate() {
        let r = if i == 0 { Rect::new(0.0, 0.0, x, 301.0) } else { Rect::new(x, 0.0, 800.0 - x, 301.0) };
        scene.push_clip(r);
        scene.color_image(i, image, Rect::new(0.0, 0.0, 800.0, 301.0), nearest, 1.0);
        scene.pop_clip();
    }
    scene
}

fn sources() -> [Preview; 2] {
    let preview = |rgba: [u8; 8]| Preview { width: 2, height: 1, rgba: Arc::from(rgba) };
    [preview([200, 36, 4, 255, 45, 80, 12, 255]), preview([8, 9, 92, 255, 107, 94, 203, 128])]
}

fn raster(threads: usize) -> Raster {
    let mut r = Raster::with_threads(threads);
    r.upload_previews(64, &[preview_upload()]);
    r
}

#[test]
fn fresh_and_incremental_frames_agree_across_threads_and_sizes() {
    let mut retained = raster(4);
    for i in 0..=18 {
        let scene = developing(773, 310 + (i % 3) * 9, i as f32 / 18.0, i as f32 / 60.0);
        let mut fresh = raster(1);
        let a = retained.draw(&scene).unwrap();
        let b = fresh.draw(&scene).unwrap();
        let first = a.pixels.iter().zip(&b.pixels).position(|(x, y)| x != y);
        assert_eq!(first, None, "frame {i}");
    }
    let scene = developing(773, 310, 1.0, 1.0);
    retained.draw(&scene);
    assert_eq!(retained.stats.damaged_px, 0);
    retained.release_pixels();
    retained.upload_previews(64, &[preview_upload()]);
    assert!(retained.draw(&scene).unwrap().pixels.iter().any(|p| *p != 0));
    assert!(retained.stats.full);
}

#[test]
fn divider_motion_only_repaints_its_strip() {
    let mut images = sources();
    let mut retained = raster(4);
    for nearest in [false, true] {
        retained.draw(&split(&images, 397.0, nearest));
        let scene = split(&images, 406.0, nearest);
        retained.draw(&scene);
        assert!(retained.stats.damaged_px <= 301 * 32);
        assert_eq!(retained.frame().pixels[0], 0xffc82404);
        let mut fresh = raster(1);
        assert_eq!(retained.frame(), fresh.draw(&scene).unwrap());
    }
    images.swap(0, 1);
    retained.draw(&split(&images, 406.0, true));
    assert_eq!(retained.frame().pixels[0], 0xff08095c);
}

#[test]
fn one_million_cells_dirty_pages_work_in_both_orders() {
    let count = 1_000_000;
    let reversed: Vec<u32> = (0..count).rev().collect();
    for perm in [&[][..], reversed.as_slice()] {
        let mut cells = CellMirror::new();
        cells.resize(count as usize);
        let mut retained = raster(4);
        let scene = mosaic(count, perm.is_empty(), 0.0);
        retained.draw_session(&scene, &mut cells, (1, perm), false);
        assert_eq!(retained.stats.squares, 16384);
        let index = if perm.is_empty() { 0 } else { count - 1 };
        cells.apply(CellUpdate { index, packed: Cell::pack(0, CellState::Active, false, 24, 30, 0).0 });
        retained.draw_session(&scene, &mut cells, (1, perm), false);
        assert!(retained.stats.squares < 128);
        assert_ne!(retained.frame().pixels[0], 0xff111112);
        assert!(retained.stats.damaged_px < 512 * 512 / 4);
        let next = mosaic(count, perm.is_empty(), 0.12);
        retained.draw_session(&next, &mut cells, (1, perm), false);
        let mut fresh = raster(1);
        fresh.draw_session(&next, &mut cells, (1, perm), false);
        assert_eq!(retained.frame(), fresh.frame());
        let mut blank = Scene::new();
        blank.begin((512, 512), 1.0, 1.0, WindowShape::Os);
        assert!(retained.draw(&blank).unwrap().pixels.iter().all(|&v| v == 0xff141415));
    }
}

#[test]
fn only_active_cells_shimmer_and_reduced_motion_keeps_them_white() {
    let mut cells = CellMirror::new();
    cells.replace(&[Cell::pack(0, CellState::Active, false, 70, 128, 0).0; 256]);
    let batch = |time| mosaic_at(256, true, time, 512, 512, 32);
    let mut r = raster(4);
    r.draw_session(&batch(0.0), &mut cells, (0, &[]), false);
    let first = r.frame().pixels[0];
    r.draw_session(&batch(0.1), &mut cells, (0, &[]), false);
    assert_eq!(r.stats.squares, 0);
    assert_ne!(r.frame().pixels[0], first);
    r.draw_session(&batch(0.8), &mut cells, (0, &[]), true);
    assert_eq!(r.frame().pixels[0], 0xfffafafa);
    assert_eq!(r.frame().pixels[31], 0xff141415, "interior gutter");
    assert_eq!(r.frame().pixels.last(), Some(&0xfffafafa), "no outer gutter");
    r.draw_session(&batch(0.9), &mut cells, (0, &[]), true);
    assert_eq!(r.stats.damaged_px, 0);
    cells.replace(&[Cell::pack(0, CellState::Done, false, 70, 128, 0).0; 256]);
    r.draw_session(&batch(1.0), &mut cells, (0, &[]), false);
    r.draw_session(&batch(1.2), &mut cells, (0, &[]), false);
    assert_eq!(r.stats.damaged_px, 0);
    cells.apply(CellUpdate { index: 127, packed: Cell::pack(0, CellState::Active, false, 0, 92, 0).0 });
    r.draw_session(&batch(2.0), &mut cells, (0, &[]), false);
    r.draw_session(&batch(2.2), &mut cells, (0, &[]), false);
    assert_eq!(r.stats.damaged_px, 32 * 32);
}

#[test]
fn compare_media_against_the_gpu() {
    let gpu = match GpuContext::new() {
        Ok(gpu) => gpu,
        Err(err) => {
            assert!(!matches!(std::env::var("LIGHTER_RENDERER").as_deref(), Ok("gpu" | "gpu-software")), "{err}");
            eprintln!("SKIPPED: no GPU adapter: {err}");
            return;
        }
    };
    let mut renderer = Renderer::new(&gpu, OFFSCREEN_FORMAT);
    renderer.upload_previews(&gpu, 64, vec![preview_upload()]);
    let mut cells = CellMirror::new();
    cells.replace(
        &(0..16384)
            .map(|i| {
                let state = match i % 4 {
                    0 => CellState::Done,
                    1 => CellState::Queued,
                    2 => CellState::Active,
                    _ => CellState::Settled,
                };
                Cell::pack(0, state, false, 23, i as u8, (i / 4 % 32) as u8).0
            })
            .collect::<Vec<_>>(),
    );
    renderer.sync_cells(&gpu, &mut cells);
    renderer.sync_permutation(&gpu, 1, &[]);
    for (name, scene) in [
        ("activity", sweeping(0.4, 1.)),
        ("activity fractional DPI", sweeping(1.6, 1.25)),
        ("active cells", mosaic_at(64, true, 1.2, 512, 512, 64)),
        ("preview", developing(640, 336, 1.0, 0.0)),
        ("develop", developing(640, 336, 0.52, 0.023)),
        ("loupe", split(&sources(), 399.0, false)),
        ("nearest", split(&sources(), 401.0, true)),
        ("mosaic", mosaic(16384, true, 0.05)),
        ("uneven rows", uneven(MOSAIC_ROW_MAJOR)),
        ("uneven columns", uneven(0)),
    ] {
        let mut cpu = raster(3);
        cpu.draw_session(&scene, &mut cells, (1, &[]), false);
        let target = Offscreen::new(&gpu, scene.size_px.0, scene.size_px.1);
        renderer.draw(&gpu, &target.view, &scene, false);
        let pixels = target.read_premultiplied(&gpu).unwrap();
        let mut worst = 0;
        let mut over = 0;
        for (p, &c) in pixels.chunks_exact(4).zip(&cpu.frame().pixels) {
            let [b, g, r, a] = c.to_le_bytes();
            let diff = p.iter().zip([r, g, b, a]).map(|(&x, y)| x.abs_diff(y)).max().unwrap();
            worst = worst.max(diff);
            over += usize::from(diff > 2);
        }
        eprintln!("{name} maximum channel delta {worst}, {over} pixels over 2");
        assert!(worst <= 2, "{name}: {over} pixels differ by >2 (max {worst})");
    }
}

/// Run explicitly on an optimized build to report the price of active, animated scenes.
/// This includes cell reduction and the paint itself, excluding winit presentation.
#[test]
#[ignore = "optimized benchmark"]
fn animated_frame_cost() {
    let mut renderer = raster(6);
    let mut cells = CellMirror::new();
    cells.resize(1_000_000);
    for name in ["develop", "mosaic", "all-active", "loupe"] {
        if name == "all-active" {
            cells.replace(&vec![Cell::pack(0, CellState::Active, false, 70, 128, 0).0; 1_000_000]);
        }
        let images = sources();
        let mut times = Vec::new();
        for i in 0..130 {
            let t = i as f32 / 60.0;
            let scene = match name {
                "develop" => developing(1840, 672, 0.2 + t * 0.2, t),
                "all-active" => mosaic_at(1_000_000, true, t, 1840, 672, 12),
                "mosaic" => {
                    cells.apply(CellUpdate {
                        index: i * 3500,
                        packed: Cell::pack(0, CellState::Active, false, 30, 19, 0).0,
                    });
                    mosaic(1_000_000, true, t)
                }
                _ => split(&images, 400.0 + 200.0 * t.sin(), false),
            };
            let start = Instant::now();
            renderer.draw_session(&scene, &mut cells, (1, &[]), false);
            if i >= 10 {
                times.push(start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        times.sort_by(f64::total_cmp);
        eprintln!("{name}: p50 {:.3} ms, p95 {:.3} ms, p99 {:.3} ms", times[60], times[114], times[118]);
    }
}
