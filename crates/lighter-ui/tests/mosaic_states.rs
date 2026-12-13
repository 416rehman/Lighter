//! Regression coverage for the queued, active and completed mosaic colors.
mod common;

use common::{FixtureBackend, FixtureState, Harness, Image, cell, file};
use lighter_ui::backend::SurfaceKind;
use lighter_ui::cells::{CellState, DECAY_MAX};
use lighter_ui::layout::{FillOrder, PxRect, mosaic_geometry};

fn batch() -> (FixtureBackend, Harness) {
    let mut state = FixtureState::default();
    for i in 0..120 {
        let name = format!("drawing-{i:05}.svg");
        state.files.push(file(&name, 0, SurfaceKind::Image, 14_600));
        state.cells.push(cell(0, CellState::Queued, 0, i).0);
    }
    let backend = FixtureBackend::new(state);
    let mut h = Harness::new(Box::new(backend.clone()), (920.0, 336.0), 1.0).unwrap();
    h.step_to(1.0);
    (backend, h)
}

fn start(backend: &FixtureBackend, index: usize) {
    let mut state = backend.state.borrow_mut();
    let active = cell(0, CellState::Active, 0, index as u32);
    state.set_cell(index, active.with_decay(DECAY_MAX));
    // A driver can report actual progress in the same batch as the state change.
    state.set_cell(index, cell(0, CellState::Active, 12, index as u32));
}

fn center() -> (usize, PxRect) {
    let top = lighter_ui::ui::chrome::HitParams::MOUSE.strip_height() as i32;
    let grid = mosaic_geometry(PxRect::new(0, top, 920, 336 - top), 120, 1.0, FillOrder::ColumnMajor);
    let index = grid.square_at(467.0, 168.0).unwrap();
    (index as usize, grid.bounds(index))
}

fn pixels(img: &Image) -> impl Iterator<Item = [u8; 3]> + '_ {
    let (_, r) = center();
    let xs = (r.x + 1) as u32..(r.x + r.w - 1) as u32;
    let ys = (r.y + 1) as u32..(r.y + r.h - 1) as u32;
    ys.flat_map(move |y| xs.clone().map(move |x| img.rgb(x, y)))
}

#[test]
fn original_mosaic_colors_and_completion_pulse() {
    let (backend, mut h) = batch();
    let (index, r) = center();
    let queued = h.render();
    assert!(pixels(&queued).all(|rgb| rgb == [17, 17, 18]));
    assert_eq!(queued.rgb((r.x - 1) as u32, 168), [38, 38, 40]);
    start(&backend, index);
    h.step_to(1.6);
    let active = h.render();
    assert!(pixels(&active).all(|[r, g, b]| r >= 204 && r <= g && g <= b && b - r <= 7));
    assert!(pixels(&active).any(|[r, _, b]| b > r), "a fine screen across the light frontier");
    h.step_to(2.0);
    let still_running = h.render();
    assert!(pixels(&active).ne(pixels(&still_running)), "moves while progress stays at 12%");
    assert_eq!(active.rgb((r.x - 2) as u32, 168), still_running.rgb((r.x - 2) as u32, 168));
    backend.state.borrow_mut().finish(index, 46);
    let pulse = h.render().rgb(467, 168);
    h.step_to(2.7);
    let done = h.render();
    let graphite = done.rgb(467, 168);
    assert!(pixels(&done).all(|p| p == graphite));
    assert!(graphite[0] > 17 && graphite[0] < 140 && graphite[0] < pulse[0]);
    h.step_to(3.2);
    assert!(pixels(&done).eq(pixels(&h.render())));
}

#[test]
fn reduced_motion_keeps_active_cells_at_the_frontier_color() {
    let (backend, mut h) = batch();
    h.ui.set_reduced_motion(true);
    for i in 0..120 {
        start(&backend, i);
    }
    for t in [1.02, 2.0] {
        h.step_to(t);
        assert!(pixels(&h.render()).all(|p| p == [250; 3]));
    }
}
