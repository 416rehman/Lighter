//! Headless performance checks: 1,000,000 cells in MICRO_MOSAIC with live cell updates, GPU time
//! from timestamp queries, and a live-resize sweep. Prints tables; run with
//! `cargo test -p lighter-ui --release --test perf -- --nocapture` for CPU numbers that mean
//! something (GPU numbers are the same in debug builds).

mod common;

use std::time::Instant;

use common::{FixtureBackend, Harness, million, mixed_session};
use lighter_ui::cells::{Cell, CellState, DECAY_MAX};
use lighter_ui::layout::Tier;

const WARMUP: usize = 30;
const FRAMES: usize = 240;
/// Cells changing state per frame: a busy engine finishing ~240k files/s at 120 FPS.
const UPDATES_PER_FRAME: usize = 2_000;
/// Budget of the mosaic passes for 1M cells (reduce + squares), per the brief.
const MOSAIC_BUDGET_MS: f64 = 1.5;
/// A 120 Hz frame.
const FRAME_BUDGET_MS: f64 = 1000.0 / 120.0;

struct Report {
    name: &'static str,
    gpu_compute: Vec<f64>,
    gpu_render: Vec<f64>,
    gpu_total: Vec<f64>,
    cpu: Vec<f64>,
    squares: u32,
    draw_calls: u32,
}

fn pct(v: &mut [f64], q: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v.get(((v.len().max(1) - 1) as f64 * q).round() as usize).copied().unwrap_or(f64::NAN)
}

fn run(name: &'static str, size: (f32, f32), scale: f32) -> Option<Report> {
    let backend = FixtureBackend::new(million(&[(0, 1_000_000)], 0.4));
    let state = backend.state.clone();
    let mut h = Harness::new(Box::new(backend), size, scale)?;
    if h.gpu_renderer()?.is_software_adapter() {
        eprintln!("{name}: software GPU adapter; skipping 120 Hz timing");
        return None;
    }
    if !h.gpu_renderer()?.profiling_supported() {
        eprintln!("{name}: adapter has no timestamp queries; skipping GPU timing");
        return None;
    }
    h.gpu_renderer()?.set_profiling(true);
    h.step_to(0.5);
    assert_eq!(h.ui.tier(), Tier::MicroMosaic);

    let mut report = Report {
        name,
        gpu_compute: Vec::new(),
        gpu_render: Vec::new(),
        gpu_total: Vec::new(),
        cpu: Vec::new(),
        squares: 0,
        draw_calls: 0,
    };
    let mut next = 400_000usize;
    for frame in 0..WARMUP + FRAMES {
        {
            let mut s = state.borrow_mut();
            for _ in 0..UPDATES_PER_FRAME {
                let i = next % 1_000_000;
                next += 1;
                let c = Cell(s.cells[i]);
                s.set_cell(i, Cell::pack(c.group(), CellState::Done, false, 70, c.luma_hash(), DECAY_MAX));
            }
        }
        h.now += 1.0 / 120.0;
        let started = Instant::now();
        let stats = h.frame();
        let cpu = started.elapsed().as_secs_f64() * 1e3;
        if frame >= WARMUP {
            report.cpu.push(cpu);
            report.squares = stats.squares;
            report.draw_calls = stats.draw_calls;
            if let Some(t) = h.gpu_renderer()?.take_gpu_times() {
                report.gpu_compute.push(t.compute_ms);
                report.gpu_render.push(t.render_ms);
                report.gpu_total.push(t.total_ms);
            }
        }
    }
    Some(report)
}

#[test]
fn one_million_cells_fit_a_120hz_frame() {
    let mut reports = Vec::new();
    for (name, size, scale) in [
        ("920x336 @2x (default window, Retina/200%)", (920.0, 336.0), 2.0),
        ("1920x1080 @1x (maximized 1080p)", (1920.0, 1080.0), 1.0),
        ("1920x1080 @2x (maximized 4K)", (1920.0, 1080.0), 2.0),
    ] {
        if let Some(r) = run(name, size, scale) {
            reports.push(r);
        }
    }
    if reports.is_empty() {
        return;
    }
    eprintln!("\n1,000,000 cells, {UPDATES_PER_FRAME} cell updates/frame, {FRAMES} frames (ms):");
    eprintln!(
        "{:<44} {:>8} {:>7} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "", "squares", "draws", "reduce50", "render50", "gpu50", "gpu99", "cpu50"
    );
    for r in &mut reports {
        let reduce = pct(&mut r.gpu_compute, 0.5);
        let render = pct(&mut r.gpu_render, 0.5);
        let total50 = pct(&mut r.gpu_total, 0.5);
        let total99 = pct(&mut r.gpu_total, 0.99);
        let cpu50 = pct(&mut r.cpu, 0.5);
        eprintln!(
            "{:<44} {:>8} {:>7} {:>9.3} {:>9.3} {:>9.3} {:>9.3} {:>9.3}",
            r.name, r.squares, r.draw_calls, reduce, render, total50, total99, cpu50
        );
        assert!(r.draw_calls <= 3, "{}: {} draw calls", r.name, r.draw_calls);
        assert!(total99 < FRAME_BUDGET_MS, "{}: GPU p99 {total99:.3} ms exceeds a 120 Hz frame", r.name);
    }
    let default = &mut reports[0];
    let reduce = pct(&mut default.gpu_compute, 0.5);
    let total = pct(&mut default.gpu_total, 0.5);
    assert!(
        total < MOSAIC_BUDGET_MS,
        "default window: GPU {total:.3} ms (reduce {reduce:.3}) over {MOSAIC_BUDGET_MS} ms"
    );
}

/// Release-build p99 budget for CPU layout and scene construction during resize.
const RESIZE_BUDGET_TILES_MS: f64 = 1.0;
const RESIZE_BUDGET_MOSAIC_MS: f64 = 0.3;

/// Name, fixture and CPU budget per resize frame.
type Session = (&'static str, fn() -> common::FixtureState, f64);

const SESSIONS: [Session; 5] = [
    ("idle", common::FixtureState::default, RESIZE_BUDGET_TILES_MS),
    ("24 files", || mixed_session(24, 17, 2, 42), RESIZE_BUDGET_TILES_MS),
    ("100 files", || mixed_session(100, 60, 4, 50), RESIZE_BUDGET_TILES_MS),
    ("1,000,000 files", || million(&[(0, 1_000_000)], 0.4), RESIZE_BUDGET_MOSAIC_MS),
    (
        "grouped, 7 groups",
        || million(&[(0, 40_000), (1, 9_000), (2, 300), (3, 2_000), (4, 15), (5, 1), (6, 700)], 0.6),
        RESIZE_BUDGET_MOSAIC_MS,
    ),
];

/// A headless `Ui` over `state` (no GPU: these checks measure the CPU side), settled for 2 s at
/// `size` and `scale`.
fn settled_ui(
    state: common::FixtureState,
    size: (f32, f32),
    scale: f32,
) -> (lighter_ui::ui::Ui, std::rc::Rc<std::cell::RefCell<common::FixtureState>>, lighter_ui::scene::Scene, f64) {
    use lighter_ui::backend::Waker;
    use lighter_ui::scene::{Scene, WindowShape};
    use lighter_ui::text::TextSystem;
    use lighter_ui::theme::geometry;
    use lighter_ui::ui::{Ui, UiOptions};

    let backend = FixtureBackend::new(state);
    let shared = backend.state.clone();
    let options = UiOptions {
        shape: WindowShape::Shader { radius: geometry::CORNER_RADIUS },
        os_border: false,
        reduced_motion: false,
        show_backend_status: false,
    };
    let mut ui = Ui::new(Box::new(backend), TextSystem::new(), options, Waker::new(|| {}), 0.0);
    let mut scene = Scene::new();
    let mut now = 0.0;
    ui.set_size(size, scale);
    while now < 2.0 {
        now += 1.0 / 120.0;
        ui.update(now);
        ui.build(&mut scene, px(size, scale));
    }
    (ui, shared, scene, now)
}

fn px(size: (f32, f32), scale: f32) -> (u32, u32) {
    ((size.0 * scale).round() as u32, (size.1 * scale).round() as u32)
}

/// Dragging the right edge from 360 to 1920 and back, twice: the first sweep
/// may rasterise the discrete type sizes it meets for the first time; the second touches no
/// resource at all (no preview fetch or upload, no glyph, no cell upload, no permutation
/// rebuild), and every frame stays inside its CPU budget in release builds.
#[test]
fn width_sweep_touches_no_resource() {
    let widths: Vec<f32> =
        (0..=195).map(|i| 360.0 + 8.0 * i as f32).chain((0..=195).rev().map(|i| 360.0 + 8.0 * i as f32)).collect();
    eprintln!("\nwidth sweep 360 → 1920 → 360 at 640 tall, {} frames per pass (ms):", widths.len());
    eprintln!("{:<20} {:>8} {:>8} {:>8}", "", "cpu50", "cpu99", "budget");
    for (name, make, budget) in SESSIONS {
        let (mut ui, shared, mut scene, mut now) = settled_ui(make(), (360.0, 640.0), 1.0);
        let mut cpu = Vec::new();
        for pass in 0..2 {
            ui.take_glyph_uploads();
            ui.take_preview_uploads();
            ui.cells_mut().take_dirty_ranges();
            let reads = shared.borrow().surface_reads;
            let generation = ui.permutation().0;
            for &w in &widths {
                now += 1.0 / 120.0;
                let started = Instant::now();
                ui.set_size((w, 640.0), 1.0);
                ui.update(now);
                ui.build(&mut scene, (w as u32, 640));
                if pass == 1 {
                    cpu.push(started.elapsed().as_secs_f64() * 1e3);
                }
            }
            if pass == 1 {
                assert!(ui.take_glyph_uploads().is_empty(), "{name}: the second sweep rasterised glyphs");
                assert!(ui.take_preview_uploads().is_empty(), "{name}: a resize uploaded previews");
                assert_eq!(shared.borrow().surface_reads, reads, "{name}: a resize fetched a preview");
                assert!(ui.cells_mut().take_dirty_ranges().is_empty(), "{name}: a resize dirtied cells");
                assert_eq!(ui.permutation().0, generation, "{name}: a resize rebuilt the permutation");
            }
        }
        let p50 = pct(&mut cpu, 0.5);
        let p99 = pct(&mut cpu, 0.99);
        eprintln!("{name:<20} {p50:>8.3} {p99:>8.3} {budget:>8.1}");
        if !cfg!(debug_assertions) {
            assert!(p99 <= budget, "{name}: resize frame p99 {p99:.3} ms over {budget} ms");
        }
    }
}

/// Maximizing 920 × 336 to 2560 × 1440 at 150 % (3840 × 2160 px), then opening the
/// compartment: every frame of both transitions fits a 120 Hz frame on the CPU (release
/// builds), and the maximize fetches no preview, uploads no cell and keeps the permutation.
#[test]
fn maximize_and_compartment_frames_fit_a_120hz_frame() {
    use lighter_ui::layout::compartment::WindowMode;

    const FRAMES: usize = 60;
    eprintln!("\nmaximize to 3840 × 2160 px at 150 %, then compartment open, {FRAMES} frames each (ms):");
    eprintln!("{:<20} {:>10} {:>10} {:>10} {:>10}", "", "max cpu50", "max cpu99", "open cpu50", "open cpu99");
    for (name, make, _) in SESSIONS {
        let (mut ui, shared, mut scene, mut now) = settled_ui(make(), (920.0, 336.0), 1.5);
        ui.take_preview_uploads();
        ui.cells_mut().take_dirty_ranges();
        let reads = shared.borrow().surface_reads;
        let generation = ui.permutation().0;
        let mut run = |ui: &mut lighter_ui::ui::Ui, size: (f32, f32)| {
            let mut cpu = Vec::with_capacity(FRAMES);
            for _ in 0..FRAMES {
                now += 1.0 / 120.0;
                let started = Instant::now();
                ui.update(now);
                ui.build(&mut scene, px(size, 1.5));
                cpu.push(started.elapsed().as_secs_f64() * 1e3);
            }
            cpu
        };
        ui.set_window_mode(WindowMode::Maximized);
        ui.set_size((2560.0, 1440.0), 1.5);
        let mut maximize = run(&mut ui, (2560.0, 1440.0));
        assert!(ui.take_preview_uploads().is_empty(), "{name}: maximizing uploaded previews");
        assert_eq!(shared.borrow().surface_reads, reads, "{name}: maximizing fetched a preview");
        assert!(ui.cells_mut().take_dirty_ranges().is_empty(), "{name}: maximizing dirtied cells");
        assert_eq!(ui.permutation().0, generation, "{name}: maximizing rebuilt the permutation");
        ui.set_compartment(true, 84.0);
        let mut open = run(&mut ui, (2560.0, 1440.0));
        let (m50, m99) = (pct(&mut maximize, 0.5), pct(&mut maximize, 0.99));
        let (o50, o99) = (pct(&mut open, 0.5), pct(&mut open, 0.99));
        eprintln!("{name:<20} {m50:>10.3} {m99:>10.3} {o50:>10.3} {o99:>10.3}");
        if !cfg!(debug_assertions) {
            assert!(m99 <= FRAME_BUDGET_MS, "{name}: maximize frame p99 {m99:.3} ms");
            assert!(o99 <= FRAME_BUDGET_MS, "{name}: compartment frame p99 {o99:.3} ms");
        }
    }
}
