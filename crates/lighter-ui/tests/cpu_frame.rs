//! The CPU first frame against the GPU frame that replaces it: the same
//! scene, rasterised by `raster` and by `prim.wgsl`, must agree to within one 8-bit level
//! on every channel of every pixel, at the sizes, scales, text scales and window shapes a
//! cold start can open with. The GPU draws with the glyph atlas the CPU hands over, as at
//! the takeover. Also times the first frame's CPU work.

mod common;

use std::time::Instant;

use common::{FixtureBackend, FixtureState, Image};
use lighter_ui::backend::Waker;
use lighter_ui::layout::Point;
use lighter_ui::raster::Raster;
use lighter_ui::render::{GpuContext, OFFSCREEN_FORMAT, Offscreen, Renderer, wait_idle};
use lighter_ui::scene::{Scene, WindowShape};
use lighter_ui::text::TextSystem;
use lighter_ui::theme::geometry;
use lighter_ui::ui::{Ui, UiOptions};

struct Case {
    name: &'static str,
    size: (f32, f32),
    scale: f32,
    text_scale: f32,
    shape: WindowShape,
    /// Seconds since the window opened (the intro takes 0.22 s).
    time: f64,
    pointer: Option<Point>,
    reduced: bool,
}

const SHADER: WindowShape = WindowShape::Shader { radius: geometry::CORNER_RADIUS };

fn case(name: &'static str, size: (f32, f32), scale: f32, shape: WindowShape) -> Case {
    Case { name, size, scale, text_scale: 1.0, shape, time: 1.0, pointer: None, reduced: false }
}

/// Renders `c` both ways; returns (largest channel difference, pixels differing by more than 1,
/// pixels identical on every channel).
fn compare(gpu: &GpuContext, c: &Case) -> (u8, usize, usize) {
    let options = UiOptions {
        shape: c.shape,
        os_border: c.shape == WindowShape::Os,
        reduced_motion: c.reduced,
        show_backend_status: false,
    };
    let backend = Box::new(FixtureBackend::new(FixtureState::default()));
    let mut ui = Ui::new(backend, TextSystem::new(), options, Waker::new(|| {}), 0.0);
    ui.set_size(c.size, c.scale);
    ui.set_text_scale(c.text_scale);
    let px = ((c.size.0 * c.scale).round() as u32, (c.size.1 * c.scale).round() as u32);
    let mut scene = Scene::new();
    let mut raster = Raster::new();
    let mut renderer = Renderer::new(gpu, OFFSCREEN_FORMAT);
    // Step like the app does, so springs and fades are where a real frame finds them.
    let mut t = 0.0;
    while t < c.time {
        t = (t + 1.0 / 60.0).min(c.time);
        if let (Some(p), true) = (c.pointer, t >= c.time * 0.5) {
            ui.pointer_moved(p);
        }
        ui.update(t);
        ui.build(&mut scene, px);
        raster.upload_glyphs(&ui.take_glyph_uploads());
    }
    let cpu = raster.draw(&scene).expect("idle scenes are drawn on the CPU").clone();
    // The GPU gets the glyphs as the app hands them over: the CPU's atlas in one upload.
    renderer.upload_glyphs(gpu, raster.into_atlas());
    let target = Offscreen::new(gpu, px.0, px.1);
    renderer.draw(gpu, &target.view, &scene, c.reduced);
    wait_idle(gpu);
    // Both premultiplied, as stored: the comparison is in the values the compositor gets.
    let rgba = target.read_premultiplied(gpu).expect("readback");
    let mut cpu_rgba = Vec::with_capacity(rgba.len());
    for &p in &cpu.pixels {
        cpu_rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]);
    }
    save(px, &rgba, &format!("cpu_frame_{}_gpu", c.name));
    save(px, &cpu_rgba, &format!("cpu_frame_{}_cpu", c.name));
    let mut worst = 0u8;
    let (mut over, mut same) = (0, 0);
    for (g, k) in rgba.chunks_exact(4).zip(cpu_rgba.chunks_exact(4)) {
        let d = g.iter().zip(k).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        worst = worst.max(d);
        over += usize::from(d > 1);
        same += usize::from(d == 0);
    }
    (worst, over, same)
}

/// Saves premultiplied pixels as a straight-alpha PNG for review (`LIGHTER_UI_SHOTS`).
fn save(px: (u32, u32), premultiplied: &[u8], name: &str) {
    let mut rgba = premultiplied.to_vec();
    for p in rgba.chunks_exact_mut(4) {
        let a = u32::from(p[3]);
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Image { width: px.0, height: px.1, rgba }.save(name);
}

#[test]
fn cpu_frame_matches_the_gpu_frame() {
    let gpu = match GpuContext::new() {
        Ok(g) => g,
        Err(err) => {
            eprintln!("skipping GPU test: {err}");
            return;
        }
    };
    let default = geometry::WINDOW_DEFAULT;
    let cases = [
        case("default_1x", default, 1.0, WindowShape::Os),
        case("default_125", default, 1.25, WindowShape::Os),
        case("default_150", default, 1.5, WindowShape::Os),
        case("default_175", default, 1.75, WindowShape::Os),
        case("default_2x", default, 2.0, WindowShape::Os),
        case("default_2x_shader", default, 2.0, SHADER),
        case("default_1x_shader", default, 1.0, SHADER),
        case("wide_150", (1280.0, 520.0), 1.5, WindowShape::Os),
        case("compact_1x", geometry::WINDOW_MIN, 1.0, WindowShape::Os),
        case("compact_2x_shader", geometry::WINDOW_MIN, 2.0, SHADER),
        Case { text_scale: 1.5, ..case("text150_2x", default, 2.0, WindowShape::Os) },
        Case { text_scale: 2.0, ..case("text200_1x", default, 1.0, WindowShape::Os) },
        Case { time: 0.1, ..case("intro_2x", default, 2.0, WindowShape::Os) },
        Case { reduced: true, ..case("reduced_2x", default, 2.0, WindowShape::Os) },
        Case { pointer: Some(Point::new(46.0, 26.0)), ..case("dot_hover_2x", default, 2.0, WindowShape::Os) },
        Case { pointer: Some(Point::new(300.0, 160.0)), time: 1.5, ..case("lens_150", default, 1.5, SHADER) },
    ];
    let mut failures = Vec::new();
    for c in &cases {
        let (worst, over, same) = compare(&gpu, c);
        let total = (c.size.0 * c.scale).round() * (c.size.1 * c.scale).round();
        let identical = 100.0 * same as f32 / total;
        eprintln!("{:<20} max channel difference {worst}, over 1: {over}, identical: {identical:.2} %", c.name);
        if worst > 1 {
            failures.push(format!("{}: max difference {worst} ({over} pixels over 1)", c.name));
        }
    }
    assert!(failures.is_empty(), "CPU and GPU frames differ:\n{}", failures.join("\n"));
}

/// The first frame's CPU work at the default window on a 2x display: creating the UI, its
/// first build (shaping and rasterising the title and hint) and the rasteriser. Release
/// builds assert the rasteriser's 10 ms budget (run with `--release` for real numbers).
#[test]
fn first_frame_cpu_cost() {
    let started = Instant::now();
    let options =
        UiOptions { shape: WindowShape::Os, os_border: true, reduced_motion: false, show_backend_status: false };
    let backend = Box::new(FixtureBackend::new(FixtureState::default()));
    let mut ui = Ui::new(backend, TextSystem::new(), options, Waker::new(|| {}), 0.0);
    let scale = 2.0;
    let size = geometry::WINDOW_DEFAULT;
    ui.set_size(size, scale);
    ui.skip_intro();
    let created = started.elapsed();
    let px = ((size.0 * scale) as u32, (size.1 * scale) as u32);
    let mut scene = Scene::new();
    ui.update(0.0);
    ui.build(&mut scene, px);
    let built = started.elapsed();
    let mut raster = Raster::new();
    raster.upload_glyphs(&ui.take_glyph_uploads());
    let first = Instant::now();
    assert!(raster.draw(&scene).is_some());
    let first_ms = first.elapsed().as_secs_f64() * 1e3;
    let mut times: Vec<f64> = (0..20)
        .map(|_| {
            let t = Instant::now();
            raster.draw(&scene);
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    times.sort_by(f64::total_cmp);
    let (median, max) = (times[times.len() / 2], times[times.len() - 1]);
    eprintln!(
        "ui created {:.2} ms, first build {:.2} ms, raster first {first_ms:.2} ms, median {median:.2} ms, max {max:.2} ms ({}x{})",
        created.as_secs_f64() * 1e3,
        (built - created).as_secs_f64() * 1e3,
        px.0,
        px.1
    );
    if !cfg!(debug_assertions) {
        assert!(median < 10.0, "rasterising the idle frame took {median:.2} ms");
    }
}
