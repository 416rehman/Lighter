//! Offscreen renders of every slab state at 920 × 336 @1x and @2x, with pixel assertions on
//! the design tokens. Set `LIGHTER_UI_SHOTS=<dir>` to also write PNGs for visual review.

mod common;

use std::path::PathBuf;

use common::{
    FixtureBackend, FixtureState, Harness, Image, cell, file, million, mixed_session, synthetic_photo, waveform,
};
use lighter_ui::backend::{BackendEvent, NoBackend, SurfaceKind};
use lighter_ui::cells::{Cell, CellState};
use lighter_ui::layout::{Point, Tier};
use lighter_ui::ui::chrome;

const SIZE: (f32, f32) = (920.0, 336.0);
const CANVAS: [u8; 3] = [0x14, 0x14, 0x15];
const HAIRLINE_1: [u8; 3] = [0x26, 0x26, 0x28];
const PRIMARY: [u8; 3] = [0xF4, 0xF4, 0xF5];

fn close(a: [u8; 3], b: [u8; 3], tol: u8) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= tol)
}

fn harness(state: Option<FixtureState>, scale: f32) -> Option<Harness> {
    match state {
        Some(s) => Harness::new(Box::new(FixtureBackend::new(s)), SIZE, scale),
        None => Harness::new(Box::new(NoBackend), SIZE, scale),
    }
}

fn at(img: &Image, x: f32, y: f32, scale: f32) -> [u8; 3] {
    img.rgb((x * scale) as u32, (y * scale) as u32)
}

fn check_close(img: &Image, width: f32, scale: f32) {
    let d = chrome::control_target(chrome::Control::Close, width, chrome::HitParams::MOUSE).center();
    if cfg!(windows) {
        let peak = (-4..=4)
            .flat_map(|y| (-4..=4).map(move |x| at(img, d.x + x as f32, d.y + y as f32, scale)[0]))
            .max()
            .unwrap();
        assert!(peak > 120, "caption close glyph visible at {scale}x, peak {peak}");
    } else {
        assert!(close(at(img, d.x, d.y, scale), [87, 87, 88], 3), "close dot visible");
    }
}

#[test]
fn idle_tokens_are_exact() {
    for scale in [1.0f32, 2.0] {
        let Some(mut h) = harness(None, scale) else { return };
        h.step_to(1.0);
        let img = h.render();
        img.save(&format!("01_idle@{scale}x"));
        assert_eq!(at(&img, 6.0, 150.0, scale), CANVAS, "canvas_base");
        assert_eq!(img.rgb(0, (168.0 * scale) as u32), HAIRLINE_1, "1 px hairline_1 border");
        assert_eq!(img.px(0, 0)[3], 0, "corners are cut by the 10 px radius");
        check_close(&img, SIZE.0, scale);
        // The dot field: faint dots near the centre, none at the edges.
        let mut brightest = 0u8;
        for y in (60..120).map(|v| (v as f32 * scale) as u32) {
            for x in (300..360).map(|v| (v as f32 * scale) as u32) {
                brightest = brightest.max(img.rgb(x, y)[0]);
            }
        }
        assert!(brightest > CANVAS[0] + 3 && brightest < 80, "dot field visible but faint: {brightest}");
        // Title "Lighter" is primary ink.
        let mut title_max = 0u8;
        for y in (140..180).map(|v| (v as f32 * scale) as u32) {
            for x in (400..520).map(|v| (v as f32 * scale) as u32) {
                title_max = title_max.max(img.rgb(x, y)[0]);
            }
        }
        assert!(title_max >= 0xF0, "title in primary_ink: {title_max}");
    }
}

#[test]
fn browse_is_visible_hoverable_and_opens_the_picker_in_a_compact_window() {
    use lighter_ui::ui::UiAction;

    for (w, h) in [(360., 216.), SIZE] {
        let Some(mut view) = Harness::new(Box::new(NoBackend), (w, h), 1.) else { return };
        view.ui.set_reduced_motion(true);
        view.step_to(0.3);
        let before = view.render();
        if w == 360. {
            before.save("01_idle_compact");
        }
        let center = view.ui.content_rect().center();
        // Browse and the muted hint share a baseline. No separate button underneath.
        let peak = |img: &Image, left: i32, right: i32, top: i32, bottom: i32| {
            let mut brightest = 0;
            for dy in top..bottom {
                for dx in left..right {
                    brightest = brightest.max(at(img, center.x + dx as f32, center.y + dy as f32, 1.)[0]);
                }
            }
            brightest
        };
        let browse = peak(&before, -120, -55, 16, 40);
        let paste = peak(&before, 0, 120, 16, 40);
        assert!(browse > 190 && paste > 120 && paste < browse, "inline action at {w}: {browse}, {paste}");
        assert!(peak(&before, -100, 100, 46, 75) < 80, "no second control at {w}");
        view.ui.take_redraw();
        view.ui.pointer_moved(Point::new(center.x - 70., center.y + 24.));
        assert!(view.ui.take_redraw(), "hover invalidates even with reduced motion");
        let hovered = view.render();
        assert!(peak(&hovered, -120, -55, 16, 40) > browse);
        if w == 920. {
            hovered.save("01_idle_hover");
        }
        view.ui.primary_button(true);
        view.ui.primary_button(false);
        assert_eq!(view.ui.take_actions().iter().filter(|a| matches!(a, UiAction::OpenPicker)).count(), 1);
    }
}

#[test]
fn idle_lens_and_intro_mid_animation() {
    for scale in [1.0f32, 2.0] {
        let Some(mut h) = harness(None, scale) else { return };
        h.step_to(0.08);
        h.render().save(&format!("01b_idle_intro_80ms@{scale}x"));
        h.step_to(1.0);
        h.ui.pointer_moved(Point::new(300.0, 210.0));
        h.step_to(1.02);
        h.ui.pointer_moved(Point::new(330.0, 200.0));
        h.step_to(1.05);
        let img = h.render();
        img.save(&format!("01c_idle_lens_moving@{scale}x"));
        h.step_to(2.0);
        let settled = h.render();
        settled.save(&format!("01d_idle_lens_settled@{scale}x"));
        // Dots under the lens are brighter than the same dots without it.
        let mut lens = 0u8;
        let mut far = 0u8;
        for y in (190..215).map(|v| (v as f32 * scale) as u32) {
            for x in (315..345).map(|v| (v as f32 * scale) as u32) {
                lens = lens.max(settled.rgb(x, y)[0]);
            }
            for x in (585..615).map(|v| (v as f32 * scale) as u32) {
                far = far.max(settled.rgb(x, y)[0]);
            }
        }
        assert!(lens > far + 10, "lens brightens nearby dots ({lens} vs {far})");
    }
}

#[test]
fn drag_over_rim_and_contraction() {
    for scale in [1.0f32, 2.0] {
        let Some(mut h) = harness(Some(FixtureState::default()), scale) else { return };
        h.step_to(1.0);
        h.ui.drag_hovered(PathBuf::from("hero_a.png"));
        h.ui.flush_input();
        h.step_to(1.06);
        h.render().save(&format!("02a_drag_over_60ms@{scale}x"));
        h.step_to(1.6);
        let img = h.render();
        img.save(&format!("02_drag_over@{scale}x"));
        assert_eq!(img.rgb(0, (168.0 * scale) as u32), PRIMARY, "rim cross-fades to primary_ink");
        h.ui.drag_cancelled();
        h.step_to(2.5);
        let back = h.render();
        assert_eq!(back.rgb(0, (168.0 * scale) as u32), HAIRLINE_1, "drag out reverses");
    }
}

/// Pixels at least this bright on every channel: only primary ink, never a tile dimmed to 0.35.
fn bright(p: [u8; 3]) -> bool {
    p.iter().all(|&c| c >= 0xE0)
}

/// Mean of `(channel sum − canvas sum)` over a logical rect: how far a region sits above canvas.
fn lift(img: &Image, x: (f32, f32), y: (f32, f32), scale: f32) -> f64 {
    let canvas: f64 = CANVAS.iter().map(|&c| f64::from(c)).sum();
    let (mut sum, mut n) = (0.0, 0.0);
    for py in ((y.0 * scale) as u32)..((y.1 * scale) as u32) {
        for px in ((x.0 * scale) as u32)..((x.1 * scale) as u32) {
            sum += img.rgb(px, py).iter().map(|&c| f64::from(c)).sum::<f64>() - canvas;
            n += 1.0;
        }
    }
    sum / n
}

/// A named session for tests that run the same steps over several sessions.
type NamedSession = (&'static str, fn() -> FixtureState);

#[test]
fn drag_over_a_session_dims_files_under_release() {
    // Over a session the files stay and dim to 0.35, and `Release` shows centred.
    // The 24-file case exercises a wrapped grid.
    let sessions: [NamedSession; 3] = [
        ("10_files", || mixed_session(10, 10, 0, 0)),
        ("24_files", || mixed_session(24, 24, 0, 0)),
        ("1m_files", || {
            // The "million" workload leaves a ragged active frontier even at 1.0.
            // Hold the lighting still here so we measure only the drag-over opacity.
            let mut s = FixtureState::default();
            s.cells = (0..1_000_000).map(|i| cell(0, CellState::Done, 60 + (i % 35) as u8, i).0).collect();
            s
        }),
    ];
    for (name, session) in sessions {
        for scale in [1.0f32, 2.0] {
            let Some(mut h) = harness(Some(session()), scale) else { return };
            h.step_to(1.5);
            let before = h.render();
            h.ui.drag_hovered(PathBuf::from("hero_a.png"));
            h.ui.flush_input();
            h.step_to(2.0);
            let img = h.render();
            img.save(&format!("02b_drag_over_{name}@{scale}x"));
            // Away from the title block the session keeps 0.35 of its lift above canvas.
            let (x, y) = ((40.0, 300.0), (60.0, 140.0));
            let ratio = lift(&img, x, y, scale) / lift(&before, x, y, scale);
            assert!((0.25..0.45).contains(&ratio), "{name}@{scale}: dimmed to {ratio:.3}");
            // `Release` is the only primary ink inside the slab; the rim lights at the edge.
            let title = |px: u32, py: u32| {
                let (x, y) = (px as f32 / scale, py as f32 / scale);
                (330.0..590.0).contains(&x) && (120.0..200.0).contains(&y)
            };
            let (mut inside, mut outside) = (0, 0);
            for py in (50.0 * scale) as u32..(326.0 * scale) as u32 {
                for px in (10.0 * scale) as u32..(910.0 * scale) as u32 {
                    if bright(img.rgb(px, py)) {
                        if title(px, py) { inside += 1 } else { outside += 1 }
                    }
                }
            }
            assert!(inside as f32 > 150.0 * scale * scale, "{name}@{scale}: Release drawn ({inside})");
            assert_eq!(outside, 0, "{name}@{scale}: nothing else at full ink");
            assert_eq!(img.rgb(0, (168.0 * scale) as u32), PRIMARY, "{name}@{scale}: rim lit");
            // Leaving restores the session in 180 ms.
            h.ui.drag_cancelled();
            h.step_to(2.5);
            let after = h.render();
            let ratio = lift(&after, x, y, scale) / lift(&before, x, y, scale);
            assert!((ratio - 1.0).abs() < 0.02, "{name}@{scale}: restored to {ratio:.3}");
            assert!(!h.ui.needs_frame(), "{name}@{scale}: settles");
        }
    }
}

fn single_session(progress: u8) -> FixtureState {
    let mut s = FixtureState::default();
    s.files.push(file("studio_hero.png", 0, SurfaceKind::Image, 18_400_000));
    s.cells.push(cell(0, CellState::Active, progress, 1).0);
    s.previews.push(Some(synthetic_photo(1024, 683, 2)));
    s.waveforms.push(None);
    s
}

#[test]
fn long_job_moves_at_fixed_progress_and_batch_controls_stay_out_of_the_drag_strip() {
    use lighter_ui::backend::{RunAction, RunState};
    use lighter_ui::ui::{Focus, Hit, Key};
    let mut s = single_session(32);
    s.run = Some(RunState::Running);
    s.files[0] = file("recording.mp4", 2, SurfaceKind::Video, 175_000_000);
    s.cells[0] = cell(2, CellState::Active, 32, 1).0;
    let backend = FixtureBackend::new(s);
    let shared = backend.state.clone();
    let Some(mut h) = Harness::new(Box::new(backend), SIZE, 1.) else { return };
    h.step_to(2.2);
    let first = h.render();
    first.save("03e_running");
    h.step_to(2.8);
    let second = h.render();
    second.save("03f_running");
    if std::env::var_os("LIGHTER_ACTIVITY_CAPTURE").is_some() {
        for frame in 0..72 {
            h.now = 5. + f64::from(frame) / 30.;
            h.render().save(&format!("running_{frame:03}"));
        }
    }
    let changed = (60..250)
        .flat_map(|y| (30..890).map(move |x| (x, y)))
        .filter(|&(x, y)| first.rgb(x, y)[0].abs_diff(second.rgb(x, y)[0]) > 8)
        .count();
    assert!(changed > 1000, "motion at unchanged progress, {changed} pixels");
    let target = |ui: &lighter_ui::ui::Ui, action| {
        let p = (0..920).map(|x| Point::new(x as f32, 19.)).find(|p| ui.hit_test_at(*p) == Hit::Batch(action)).unwrap();
        assert_eq!(chrome::nc_code(ui.hit_test_at(p), ui.hit_params().mode), chrome::nc::HTCLIENT);
        p
    };
    for (state, action) in [
        (RunState::Running, RunAction::Pause),
        (RunState::Paused, RunAction::Resume),
        (RunState::Running, RunAction::Stop),
        (RunState::Stopped, RunAction::Clear),
    ] {
        shared.borrow_mut().run = Some(state);
        h.ui.update(h.now);
        let p = target(&h.ui, action);
        h.ui.pointer_moved(p);
        h.ui.primary_button(true);
        h.ui.primary_button(false);
        if action == RunAction::Clear {
            assert!(
                matches!(h.ui.take_actions().as_slice(), [lighter_ui::ui::UiAction::ConfirmClearBatch { .. }]),
                "clearing unfinished batch requests confirmation first"
            );
            h.ui.confirm_clear_batch();
        }
        assert_eq!(shared.borrow_mut().commands.pop(), Some((action, None)));
        for _ in 0..12 {
            if h.ui.focus() == Some(Focus::Batch(action)) {
                break;
            }
            h.ui.key(Key::Tab, true);
        }
        assert_eq!(h.ui.focus(), Some(Focus::Batch(action)));
        assert!(h.ui.key(Key::Enter, true));
        if action == RunAction::Clear {
            assert!(
                matches!(h.ui.take_actions().as_slice(), [lighter_ui::ui::UiAction::ConfirmClearBatch { .. }]),
                "clearing unfinished batch via Enter requests confirmation first"
            );
            h.ui.confirm_clear_batch();
        }
        assert_eq!(shared.borrow_mut().commands.pop(), Some((action, None)));
    }
}

#[test]
fn single_file_develops_then_settles() {
    for scale in [1.0f32, 2.0] {
        let backend = FixtureBackend::new(single_session(5));
        let shared = backend.state.clone();
        let Some(mut h) = Harness::new(Box::new(backend), SIZE, scale) else { return };
        h.step_to(0.09);
        h.render().save(&format!("03a_entrance_90ms@{scale}x"));
        h.step_to(0.3);
        h.render().save(&format!("03b_develop_aura_structure@{scale}x"));
        for (k, p) in [(0, 30u8), (1, 65)] {
            let c = Cell(shared.borrow().cells[0]);
            shared.borrow_mut().set_cell(0, Cell::pack(0, CellState::Active, false, p, c.luma_hash(), 0));
            h.step_to(0.6 + k as f64 * 0.3);
            h.render().save(&format!("03c_develop_{p}pct@{scale}x"));
        }
        assert_eq!(h.ui.tier(), Tier::Single);
        shared.borrow_mut().finish(0, 88);
        h.step_to(1.4);
        h.render().save(&format!("03d_done_countup@{scale}x"));
        h.step_to(3.0);
        let img = h.render();
        img.save(&format!("03_single_file@{scale}x"));
        // Savings label in savings_accent somewhere along the bottom-left label baseline.
        let mut accent = false;
        for y in ((336 - 34)..(336 - 18)).map(|v| (v as f32 * scale) as u32) {
            for x in (100..400).map(|v| (v as f32 * scale) as u32) {
                let [r, g, b] = img.rgb(x, y).map(i32::from);
                if g > r + 20 && g > b + 10 {
                    accent = true;
                }
            }
        }
        assert!(accent, "−88% drawn in savings_accent");
        assert!(!h.ui.needs_frame(), "done and settled: no frames");
    }
}

#[test]
fn dual_split_with_document() {
    for scale in [1.0f32, 2.0] {
        let mut s = FixtureState::default();
        let mut a = file("studio_hero.png", 0, SurfaceKind::Image, 18_400_000);
        a.bytes_out = Some(2_200_000);
        let mut b = file("keynote_deck.pdf", 1, SurfaceKind::Document, 42_000_000);
        b.bytes_out = Some(5_400_000);
        s.files = vec![a, b];
        s.cells = vec![cell(0, CellState::Done, 88, 3).0, cell(1, CellState::Done, 87, 4).0];
        s.previews = vec![Some(synthetic_photo(1024, 768, 5)), None];
        s.waveforms = vec![None, None];
        let Some(mut h) = harness(Some(s), scale) else { return };
        h.step_to(1.5);
        let img = h.render();
        img.save(&format!("04_dual_file_split@{scale}x"));
        assert_eq!(h.ui.tier(), Tier::Dual);
        assert_eq!(at(&img, 460.0, 120.0, scale), HAIRLINE_1, "seam between the two tiles");
    }
}

#[test]
fn ten_files_single_row() {
    for scale in [1.0f32, 2.0] {
        let mut s = mixed_session(10, 7, 1, 64);
        s.files[7].kind = SurfaceKind::Other;
        s.previews[7] = None;
        let Some(mut h) = harness(Some(s), scale) else { return };
        h.step_to(1.5);
        let img = h.render();
        img.save(&format!("05_ten_files_single_row@{scale}x"));
        assert_eq!(h.ui.tier(), Tier::SingleRow);
        assert_eq!(at(&img, 92.0, 150.0, scale), HAIRLINE_1, "1 px seam on the shared edge");
        assert!(close(at(&img, 870.0, 150.0, scale), [0x11, 0x11, 0x12], 1), "queued tile is control_compartment");
    }
}

#[test]
fn twenty_four_files_grid_wrap() {
    for scale in [1.0f32, 2.0] {
        let mut s = mixed_session(24, 17, 2, 42);
        s.files[10] = file("ambient.wav", 3, SurfaceKind::Audio, 30_000_000);
        s.files[10].bytes_out = Some(18_000_000);
        s.cells[10] = cell(3, CellState::Done, 41, 99).0;
        s.previews[10] = None;
        s.waveforms[10] = Some(waveform(3));
        let Some(mut h) = harness(Some(s), scale) else { return };
        h.step_to(1.5);
        let img = h.render();
        img.save(&format!("06_twentyfour_files_grid@{scale}x"));
        assert_eq!(h.ui.tier(), Tier::GridWrap);
        assert_eq!(at(&img, 400.0, h.ui.content_rect().center().y, scale), HAIRLINE_1, "row seam");
    }
}

#[test]
fn svg_batch_with_hovered_file() {
    // The 120-file batch that used to lose the gear against the moving frontier.
    let mut s = FixtureState::default();
    for i in 0..120 {
        let mut f = file(&format!("drawing-{i:05}.svg"), 0, SurfaceKind::Image, 14_600);
        let (state, value) = match i {
            0..96 => {
                f.bytes_out = Some(7_800);
                (CellState::Done, 46)
            }
            96..112 => (CellState::Active, ((i * 29) % 100) as u8),
            _ => (CellState::Queued, 0),
        };
        s.cells.push(cell(0, state, value, i).0);
        s.files.push(f);
        s.previews.push(None);
        s.waveforms.push(None);
    }
    let Some(mut h) = harness(Some(s), 1.0) else { return };
    h.step_to(1.0);
    h.ui.pointer_moved(Point::new(99.0, h.ui.content_rect().y + 23.0));
    for (t, name) in [(1.5, "moving"), (1.8, "later"), (2.2, "reduced")] {
        h.ui.set_reduced_motion(name == "reduced");
        h.step_to(t);
        let img = h.render();
        img.save(&format!("06b_svg_batch_{name}"));
        let g = chrome::gear_center(SIZE.0);
        let (x, y) = (g.x as u32, g.y as u32);
        let mut brightest = 0;
        for j in (y - 7)..=(y + 7) {
            for i in (x - 7)..=(x + 7) {
                brightest = brightest.max(img.rgb(i, j)[1]);
            }
        }
        let behind = img.rgb(x, y)[1];
        assert!(brightest.saturating_sub(behind) >= 90, "gear contrast on {name} ({brightest} vs {behind})");
        check_close(&img, SIZE.0, 1.0);
    }
}

#[test]
fn failed_video_files_are_distinct_and_show_scrollable_details() {
    use lighter_ui::cells::VALUE_ERROR;

    let mut s = mixed_session(8, 0, 0, 0);
    for i in 0..8 {
        let name = format!("2026-10-05 22-53-{i:02}.mp4");
        let mut f = file(&name, 2, SurfaceKind::Video, 175_000_000);
        if i == 7 {
            f.bytes_out = Some(90_000_000);
            s.cells[i] = cell(2, CellState::Done, 49, i as u32).0;
        } else {
            f.error = Some(format!("Video encoder failed\n{}Final detail", "Could not decode frame.\n".repeat(30)));
            s.cells[i] = cell(2, CellState::Settled, VALUE_ERROR, i as u32).0;
        }
        s.files[i] = f;
    }
    let Some(mut h) = Harness::new(Box::new(FixtureBackend::new(s)), (1336.0, 392.0), 1.0) else { return };
    h.step_to(1.0);
    let img = h.render();
    img.save("06c_video_errors");
    let failed = img.rgb(40, 136);
    let done = img.rgb(7 * 167 + 40, 136);
    assert!(failed[0] > failed[1] && failed != done, "failed {failed:?} done {done:?}");
    h.ui.pointer_moved(Point::new(248.0, 150.0));
    h.step_to(1.1);
    assert!(!h.ui.scroll_file_tip(-1.0));
    h.step_to(1.9);
    h.render().save("06d_video_hover");
    assert!(h.ui.scroll_file_tip(-15.0));
    h.render().save("06e_video_scrolled");
    h.ui.pointer_left();
    h.step_to(2.0);
    assert!(!h.ui.scroll_file_tip(-1.0));
}

#[test]
fn one_million_files_micro_mosaic() {
    for scale in [1.0f32, 2.0] {
        let Some(mut h) = harness(Some(million(&[(0, 1_000_000)], 0.64)), scale) else { return };
        h.step_to(1.0);
        let img = h.render();
        img.save(&format!("07_one_million_files_mosaic@{scale}x"));
        assert_eq!(h.ui.tier(), Tier::MicroMosaic);
        // The waiting region contains only the queued surface and its interior seams.
        for y in (110..130).map(|v| (v as f32 * scale) as u32) {
            for x in (800..830).map(|v| (v as f32 * scale) as u32) {
                let rgb = img.rgb(x, y);
                assert!(matches!(rgb, [17, 17, 18] | [38, 38, 40]), "waiting file at {x},{y}: {rgb:?}");
            }
        }
    }
}

#[test]
fn grouped_images_and_docs() {
    for scale in [1.0f32, 2.0] {
        let Some(mut h) = harness(Some(million(&[(0, 500), (1, 100)], 0.82)), scale) else { return };
        h.step_to(1.0);
        let img = h.render();
        img.save(&format!("08_grouped_500img_100docs@{scale}x"));
        assert_eq!(h.ui.tier(), Tier::Grouped);
    }
}

#[test]
fn growing_session_morphs_from_tiles_to_mosaic() {
    let scale = 1.0;
    let backend = FixtureBackend::new(mixed_session(24, 10, 2, 40));
    let shared = backend.state.clone();
    let Some(mut h) = Harness::new(Box::new(backend), SIZE, scale) else { return };
    h.step_to(1.0);
    {
        let mut s = shared.borrow_mut();
        for i in 24..400 {
            let packed = cell(0, CellState::Queued, 0, i).0;
            s.cells.push(packed);
            s.updates.push(lighter_ui::cells::CellUpdate { index: i, packed });
        }
        s.events.push_back(BackendEvent::FilesAdded { first: 24, count: 376 });
    }
    h.step_to(1.06);
    h.render().save("09_morph_tiles_to_mosaic_60ms@1x");
    assert_eq!(h.ui.tier(), Tier::Grouped, "images and documents: two bands");
    assert!(h.ui.needs_frame(), "the morph animates");
    h.step_to(2.0);
    h.render().save("09_morph_done@1x");
}

#[test]
fn pointer_motion_over_settled_tiles_renders_nothing() {
    use lighter_ui::backend::Waker;
    use lighter_ui::text::TextSystem;
    use lighter_ui::ui::{Ui, UiOptions};

    let backend = FixtureBackend::new(mixed_session(10, 10, 0, 0));
    let mut ui = Ui::new(Box::new(backend), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
    ui.set_size(SIZE, 1.0);
    let mut t = 0.0;
    while t < 3.0 {
        t += 1.0 / 120.0;
        ui.update(t);
    }
    assert_eq!(ui.tier(), Tier::SingleRow);
    assert!(!ui.needs_frame(), "finished tiles are static");
    ui.pointer_moved(Point::new(40.0, 150.0));
    assert!(ui.take_redraw(), "entering a tile shows its hover seam");
    ui.pointer_moved(Point::new(46.0, 170.0));
    ui.update(t + 0.01);
    assert!(!ui.take_redraw() && !ui.needs_frame(), "moving within a tile draws nothing");
    ui.pointer_moved(Point::new(140.0, 170.0));
    assert!(ui.take_redraw(), "the hover moves to the next tile");
    ui.pointer_left();
    assert!(ui.take_redraw(), "leaving clears the hover");
}

#[test]
fn accessibility_announces_phases_and_exposes_progress() {
    use lighter_ui::backend::Waker;
    use lighter_ui::text::TextSystem;
    use lighter_ui::ui::{Ui, UiOptions, a11y};

    let backend = FixtureBackend::new(mixed_session(10, 4, 2, 50));
    let shared = backend.state.clone();
    let mut ui = Ui::new(Box::new(backend), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
    ui.set_size(SIZE, 1.0);
    ui.update(0.5);
    let generation = ui.a11y_generation();
    let tree = ui.accessibility_tree();
    let label = |id| tree.nodes.iter().find(|(n, _)| *n == id).and_then(|(_, n)| n.label().map(str::to_owned));
    assert_eq!(label(a11y::STATUS).as_deref(), Some("Compressing 10 files"));
    let progress = tree.nodes.iter().find(|(n, _)| *n == a11y::PROGRESS).expect("progress node");
    assert_eq!(progress.1.numeric_value(), Some(40.0));

    for i in 4..10 {
        shared.borrow_mut().finish(i, 70);
    }
    ui.update(0.6);
    assert!(ui.a11y_generation() > generation, "completion refreshes the tree");
    let tree = ui.accessibility_tree();
    let status = tree.nodes.iter().find(|(n, _)| *n == a11y::STATUS).and_then(|(_, n)| n.label().map(str::to_owned));
    assert!(status.is_some_and(|s| s.starts_with("Done. 10 files")), "live region announces completion");
    assert!(tree.nodes.iter().all(|(n, _)| *n != a11y::PROGRESS));
}

// ---------------------------------------------------------------------------------------------
// Responsive layout

mod responsive {
    use super::*;
    use lighter_ui::backend::Waker;

    use lighter_ui::layout::{Arrangement, Rect, tile_rects_px};
    use lighter_ui::scene::{Layer, Scene, kind};
    use lighter_ui::text::TextSystem;
    use lighter_ui::ui::{Ui, UiOptions};

    const SIZES: [(f32, f32); 37] = [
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
    const SCALES: [f32; 8] = [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0];
    const TEXT_SCALES: [f32; 4] = [1.0, 1.5, 2.25, 3.0];

    fn options() -> UiOptions {
        UiOptions {
            shape: lighter_ui::scene::WindowShape::Shader { radius: lighter_ui::theme::geometry::CORNER_RADIUS },
            os_border: false,
            reduced_motion: true,
            show_backend_status: false,
        }
    }

    /// A named state and how to make its fixture.
    type Session = (&'static str, fn() -> FixtureState);

    fn sessions() -> Vec<Session> {
        vec![
            ("idle", FixtureState::default),
            ("n1", || single_session(40)),
            ("n2", || mixed_session(2, 1, 1, 30)),
            ("n10", || mixed_session(10, 7, 1, 64)),
            ("n24", || mixed_session(24, 17, 2, 42)),
            ("n100", || mixed_session(100, 60, 4, 50)),
            ("grouped7", || million(&[(0, 4000), (1, 900), (2, 30), (3, 200), (4, 15), (5, 3), (6, 70)], 0.6)),
            ("mosaic10k", || million(&[(0, 10_000)], 0.5)),
        ]
    }

    /// Scene-level checks: finite instances, label ink clear of the chrome, no labels below
    /// 72 px of slab.
    fn check(scene: &Scene, ui: &Ui, ctx: &str) {
        let s = scene.scale;
        for layer in Layer::ORDER {
            for p in scene.layer(layer) {
                assert!(p.rect.iter().chain(&p.color).all(|v| v.is_finite()), "{ctx}: non-finite instance");
                assert!(p.rect[2] >= 0.0 && p.rect[3] >= 0.0, "{ctx}: negative size");
            }
        }
        if ui.tier() == Tier::Idle {
            return;
        }
        let slab = ui.content_rect();
        let glyphs: Vec<Rect> = scene
            .layer(Layer::Overlay)
            .iter()
            .filter(|p| p.kind == kind::GLYPH && p.color[3] > 0.02)
            .map(|p| Rect::new(p.rect[0] / s, p.rect[1] / s, p.rect[2] / s, p.rect[3] / s))
            .collect();
        if slab.h < 72.0 {
            assert!(glyphs.is_empty(), "{ctx}: labels below a 72 px slab");
        }
        // Every label picks a form that fits: no ink leaves the slab.
        for g in &glyphs {
            assert!(g.x >= slab.x - 1.0 && g.right() <= slab.right() + 1.0, "{ctx}: label ink outside the slab {g:?}");
        }
        if chrome::shows_controls(ui.size()) {
            // Glyph quads carry 1 px of padding around the ink.
            let zone = Rect::new(0.0, 0.0, slab.w, slab.y).inset(1.0);
            assert!(!glyphs.iter().any(|g| g.intersects(zone)), "{ctx}: label ink meets the caption {zone:?}");
        }
    }

    /// Every state at every tested size, scale and text scale builds a finite scene whose labels
    /// keep clear of the chrome (CPU only; the GPU renders below cover the key sizes).
    #[test]
    fn scenes_are_total_at_every_size_scale_and_text_scale() {
        for (name, make) in sessions() {
            let backend = FixtureBackend::new(make());
            let mut ui = Ui::new(Box::new(backend), TextSystem::new(), options(), Waker::new(|| {}), 0.0);
            let mut scene = Scene::new();
            let mut now = 0.0;
            for &(w, h) in &SIZES {
                for &s in &SCALES {
                    for &t in &TEXT_SCALES {
                        ui.set_size((w, h), s);
                        ui.set_text_scale(t);
                        let px = (((w * s).round() as u32).max(1), ((h * s).round() as u32).max(1));
                        for _ in 0..3 {
                            now += 0.2;
                            ui.update(now);
                            ui.build(&mut scene, px);
                        }
                        check(&scene, &ui, &format!("{name} {w}×{h}@{s} t{t}"));
                    }
                }
            }
        }
    }

    fn responsive_harness(state: FixtureState, size: (f32, f32), scale: f32, t: f32) -> Option<Harness> {
        let mut h = Harness::new(Box::new(FixtureBackend::new(state)), size, scale)?;
        h.ui.set_text_scale(t);
        h.step_to(1.5);
        Some(h)
    }

    fn seam_at_first_edge(h: &mut Harness, img: &Image, ctx: &str) {
        let Arrangement::Tiles(spec) = h.ui.arrangement() else { return };
        let area = h.ui.content_rect().to_px(h.ui.scale());
        let rects = tile_rects_px(&spec, area);
        // Use the upper middle row so the lower-left label halo stays clear of
        // the sample even when a two-row grid fills a short window.
        let row = (spec.rows - 1) / 2;
        let first = spec.row_start(row) as usize;
        if spec.row_len(row) < 2 {
            return;
        }
        let x = rects[first].right() as u32;
        let y = (rects[first].y + rects[first].h / 2) as u32;
        assert!(close(img.rgb(x, y), HAIRLINE_1, 1), "{ctx}: seam on the snapped edge at x {x}: {:?}", img.rgb(x, y));
    }

    /// GPU renders at the key sizes; PNGs land in `$LIGHTER_UI_SHOTS` as `r_<w>x<h>@<s>_t<t>_<state>`.
    #[test]
    fn key_sizes_render() {
        let sizes: [((f32, f32), f32); 8] = [
            ((920.0, 336.0), 1.0),
            ((360.0, 640.0), 1.0),
            ((420.0, 900.0), 1.0),
            ((800.0, 800.0), 1.0),
            ((360.0, 200.0), 1.0),
            ((2560.0, 360.0), 1.0),
            ((1920.0, 1080.0), 1.0),
            ((2560.0, 1440.0), 1.5),
        ];
        for (size, scale) in sizes {
            for (name, make) in sessions() {
                let Some(mut h) = responsive_harness(make(), size, scale, 1.0) else { return };
                let img = h.render();
                let ctx = format!("r_{}x{}@{scale}_t1_{name}", size.0, size.1);
                img.save(&ctx);
                check(&h.scene, &h.ui, &ctx);
                seam_at_first_edge(&mut h, &img, &ctx);
                let expect = match name {
                    "idle" => Tier::Idle,
                    "n1" => Tier::Single,
                    "n2" => Tier::Dual,
                    "n10" => Tier::SingleRow,
                    "n24" | "n100" => Tier::GridWrap,
                    "grouped7" => Tier::Grouped,
                    _ => Tier::MicroMosaic,
                };
                assert_eq!(h.ui.tier(), expect, "{ctx}");
            }
        }
        // Text scale 2.25 at the reference size and the minimum window.
        for (size, scale) in [((920.0, 336.0), 1.0), ((360.0, 200.0), 1.0), ((1920.0, 1080.0), 2.0)] {
            for (name, make) in sessions().into_iter().filter(|(n, _)| ["idle", "n1", "n10", "grouped7"].contains(n)) {
                let Some(mut h) = responsive_harness(make(), size, scale, 2.25) else { return };
                let img = h.render();
                let ctx = format!("r_{}x{}@{scale}_t2.25_{name}", size.0, size.1);
                img.save(&ctx);
                check(&h.scene, &h.ui, &ctx);
            }
        }
    }

    /// Below the minimum: 50 files at 200 × 120 fall back to the compact mosaic and return to
    /// tiles when the slab grows; 100 groups merge into "Other" at 360 × 200.
    #[test]
    fn compact_fallback_and_other_merge_render() {
        let Some(mut h) = responsive_harness(mixed_session(50, 30, 2, 40), (200.0, 120.0), 1.0, 1.0) else { return };
        let img = h.render();
        img.save("r_200x120@1_t1_compact50");
        assert_eq!(h.ui.arrangement(), Arrangement::Compact);
        check(&h.scene, &h.ui, "compact 200×120");

        let groups: Vec<(u8, usize)> = (0..100u8).map(|g| (g, 20 + usize::from(g) * 3)).collect();
        let Some(mut h) = responsive_harness(million(&groups, 0.5), (360.0, 200.0), 1.0, 1.0) else { return };
        let img = h.render();
        img.save("r_360x200@1_t1_grouped100");
        assert_eq!(h.ui.tier(), Tier::Grouped);
        let draw = h.scene.mosaic.as_ref().expect("mosaic draw");
        assert_eq!(draw.bands.len(), 90, "89 bands and Other");
        assert_eq!(draw.bands.last().unwrap().files[2], 255, "Other trails");
    }

    /// A window past the GPU's texture limit renders whole at one uniform factor, never
    /// cropped. 7680 × 4320 at 300 % (23040 × 12960 px) against a 4096 px limit, so the frame
    /// can be read back: 4096 × 2304, title centred, dots and gear at both ends.
    #[test]
    fn oversized_window_renders_whole_at_one_factor() {
        let Some(mut h) = Harness::with_texture_limit(Box::new(NoBackend), (7680.0, 4320.0), 3.0, Some(4096)) else {
            return;
        };
        h.step_to(1.0);
        let img = h.render();
        img.save("r_7680x4320@3_clamped4096_idle");
        assert_eq!((img.width, img.height), (4096, 2304), "one factor for both sides");
        let s = h.ui.scale();
        assert!((s - 3.0 * 4096.0 / 23040.0).abs() < 1e-4, "layout at s·f: {s}");
        assert_eq!(h.ui.size(), (7680.0, 4320.0), "the logical size is the window's");
        // Title ink (primary) centred on the frame.
        let (mut x0, mut x1, mut y0, mut y1) = (u32::MAX, 0, u32::MAX, 0);
        for y in (h.ui.content_rect().y * s).ceil() as u32..img.height {
            for x in 0..img.width {
                if img.rgb(x, y)[0] >= 0xE0 {
                    (x0, x1, y0, y1) = (x0.min(x), x1.max(x), y0.min(y), y1.max(y));
                }
            }
        }
        let cx = (x0 + x1) as f32 / 2.0;
        assert!((cx - 2048.0).abs() < 3.0, "title centred horizontally: {x0}..{x1}");
        assert!(y0 > 1000 && y1 < 1300, "title in the middle: {y0}..{y1}");
        // The first dot and the gear are both on the frame.
        check_close(&img, 7680.0, s);
        let g = chrome::gear_center(7680.0);
        let mut gear = 0u8;
        for dy in -8..=8 {
            for dx in -8..=8 {
                gear = gear.max(at(&img, g.x + dx as f32, g.y + dy as f32, s)[0]);
            }
        }
        assert!(gear > CANVAS[0] + 20, "gear drawn at the right end ({gear})");
    }

    /// A transient message and a hover label take the bottom-left slot.
    #[test]
    fn slot_carries_messages_and_hover_labels() {
        let Some(mut h) = responsive_harness(mixed_session(10, 7, 1, 64), (920.0, 336.0), 1.0, 1.0) else { return };
        h.ui.pointer_moved(Point::new(140.0, 150.0));
        h.step_to(2.0);
        let img = h.render();
        img.save("r_920x336@1_t1_n10_hover");
        check(&h.scene, &h.ui, "hover over N=10");
        // The hovered file's name sits on the slot's upper line at x = 20.
        let mut name_ink = 0;
        for y in 290..300 {
            for x in 20..80 {
                if img.rgb(x, y)[0] > 200 {
                    name_ink += 1;
                }
            }
        }
        assert!(name_ink > 10, "hover label drawn in the slot ({name_ink})");
        h.ui.pointer_left();
        h.step_to(3.0);
        let after = h.render();
        let mut left_ink = 0;
        for y in 290..300 {
            for x in 20..80 {
                if after.rgb(x, y)[0] > 200 {
                    left_ink += 1;
                }
            }
        }
        assert_eq!(left_ink, 0, "the hover label leaves 400 ms after the pointer");

        let mut s = million(&[(0, 1_000_000)], 0.4);
        s.events.push_back(BackendEvent::Notice("Moved 12 originals back".into()));
        let Some(mut h) = responsive_harness(s, (920.0, 336.0), 1.0, 1.0) else { return };
        let img = h.render();
        img.save("r_920x336@1_t1_mosaic_message");
        check(&h.scene, &h.ui, "message over the mosaic");
    }
}
