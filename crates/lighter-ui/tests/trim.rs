//! Exercise selected-file editing through real codecs, mouse input and rendered frames.
//! Set LIGHTER_UI_SHOTS to save the before/after captures. Uses the same tool and
//! worker environment as tests/engine.rs.
mod common;

use std::time::{Duration, Instant};

use accesskit::Role;
use common::Harness;
use lighter_core::paths::Paths;
use lighter_plugin_sdk::trim::{TRIM_END, TRIM_START};
use lighter_ui::cells::CellState;
use lighter_ui::engine::{Config, EngineBackend};
use lighter_ui::layout::{Point, Rect};
use lighter_ui::scene::{Layer, kind};
use lighter_ui::ui::{Command, Key, Modifiers, UiAction};

fn step(h: &mut Harness) {
    h.now += 1.0 / 30.0;
    h.ui.update(h.now);
    h.ui.build(&mut h.scene, h.size_px);
}

fn until(h: &mut Harness, expected: &str, ready: impl Fn(&Harness) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        step(h);
        if ready(h) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected}: {:?}",
            h.ui.accessibility_tree().nodes.iter().filter_map(|(_, n)| n.label().or(n.value())).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn click(h: &mut Harness, p: Point) {
    h.ui.pointer_moved(p);
    h.ui.primary_button(true);
    step(h);
    h.ui.primary_button(false);
    step(h);
}

fn control(h: &mut Harness, role: Role, label: &str) -> Point {
    let tree = h.ui.accessibility_tree();
    let (_, node) =
        tree.nodes.iter().find(|(_, n)| n.role() == role && n.label() == Some(label)).unwrap_or_else(|| {
            panic!(
                "missing {label}: {:?}",
                tree.nodes.iter().filter_map(|(_, n)| n.label().or(n.value())).collect::<Vec<_>>()
            )
        });
    let b = node.bounds().expect("control bounds");
    Point::new((b.x0 + b.x1) as f32 / 2., (b.y0 + b.y1) as f32 / 2.)
}

fn activate(h: &mut Harness, role: Role, label: &str) {
    let p = control(h, role, label);
    click(h, p);
}

fn settle(h: &mut Harness) {
    h.ui.pointer_left();
    for _ in 0..18 {
        step(h);
    }
}

fn wait_for_button(h: &mut Harness, label: &str) {
    until(h, label, |h| {
        h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
    });
    settle(h);
}

fn drag_handle(h: &mut Harness, start: bool, fraction: f32) {
    let r = image_rect(h, Layer::Compartment, 0).unwrap();
    let y = r.center().y;
    let x = if start { r.x + 1. } else { r.right() - 1. };
    h.ui.pointer_moved(Point::new(x, y));
    h.ui.primary_button(true);
    step(h);
    h.ui.pointer_moved(Point::new(r.x + fraction * r.w, y));
    step(h);
    h.ui.primary_button(false);
    step(h);
    h.ui.pointer_left();
}

fn assert_range(h: &mut Harness, start: f64, end: f64) {
    let tree = h.ui.accessibility_tree();
    for (label, expected) in [(TRIM_START.label, start), (TRIM_END.label, end)] {
        let value = tree
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::SpinButton && n.label() == Some(label))
            .and_then(|(_, n)| n.numeric_value());
        assert!(value.is_some_and(|v| (v - expected).abs() < 0.001), "{label}: expected {expected}, got {value:?}");
    }
}

fn image_rect(h: &Harness, layer: Layer, slot: u32) -> Option<Rect> {
    let p = h.scene.layer(layer).iter().find(|p| p.kind == kind::COLOR_IMAGE && p.flags & 1 == slot)?;
    let [x, y, w, height] = p.rect;
    Some(Rect::new(x, y, w, height))
}

#[test]
fn trim_a_real_clip_from_the_file_tab() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Preview clip.mp4");
    let original = include_bytes!("../../../xtask/fixtures/clip.mp4");
    std::fs::write(&path, original).unwrap();
    let backend =
        EngineBackend::new(Config { paths: Some(Paths::rooted(root.path().join("state"))), no_plugins: true });
    backend.handle().set_work_area(1920, 1080);
    let mut h = Harness::new(Box::new(backend), (920., 640.), 1.0).unwrap();
    h.ui.set_maximized(true);
    h.ui.set_reduced_motion(true);
    h.ui.open_paths(vec![path.clone()]);
    until(&mut h, "video", |h| {
        h.ui.cells().get(0).is_some_and(|cell| matches!(cell.state(), CellState::Done | CellState::Settled))
    });
    let center = h.ui.content_rect().center();
    click(&mut h, center);
    for _ in 0..18 {
        step(&mut h);
    }
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    control(&mut h, Role::RadioButton, "Mute");
    control(&mut h, Role::RadioButton, "AVI");
    activate(&mut h, Role::RadioButton, "GIF");
    settle(&mut h);
    let nodes = h.ui.accessibility_tree().nodes;
    assert!(!nodes.iter().any(|(_, n)| matches!(n.label(), Some("Mute" | "H.265" | "H.264"))));
    h.render().save("video-gif");
    activate(&mut h, Role::RadioButton, "MP3");
    settle(&mut h);
    assert!(!h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.label() == Some("Mute")));
    h.render().save("video-convert");
    activate(&mut h, Role::Button, "Discard all changes");
    settle(&mut h);
    activate(&mut h, Role::Tab, "Trim");
    for _ in 0..18 {
        step(&mut h);
    }
    h.ui.pointer_left();
    let nodes = h.ui.accessibility_tree().nodes;
    assert!(
        nodes.iter().any(|(_, n)| n.role() == Role::Tab && n.label() == Some("Trim") && n.is_selected() == Some(true)),
        "Trim tab did not open: {:?}",
        nodes.iter().filter_map(|(_, n)| n.label()).collect::<Vec<_>>()
    );
    until(&mut h, "sandboxed filmstrip", |h| image_rect(h, Layer::Compartment, 0).is_some());
    let strip = h.scene.images[0].as_ref().unwrap();
    assert_eq!((strip.width, strip.height), (960, 54));
    let before = h.render();
    before.save("trim-video");
    // A one-second source. A zero end value means keep through the last frame.
    assert_range(&mut h, 0., 0.);
    drag_handle(&mut h, true, 0.3);
    assert_range(&mut h, 0.3, 0.);
    until(&mut h, "frame at the dragged start handle", |h| image_rect(h, Layer::Surface, 1).is_some());
    let sample = h.scene.images[1].as_ref().unwrap();
    assert_eq!((sample.width, sample.height), (320, 180));
    let after = h.render();
    after.save("trim-video-start");
    assert!(before.rgba != after.rgba, "seek updates the rendered canvas");

    drag_handle(&mut h, false, 0.8);
    assert_range(&mut h, 0.3, 0.8);
    h.render().save("trim-video-range");

    // Playback from the right edge starts again at the selected left edge.
    activate(&mut h, Role::Button, "Play trim preview");
    let first = h.scene.images[1].clone().expect("first sample");
    for _ in 0..6 {
        step(&mut h);
    }
    assert!(h.scene.images[1].as_ref() != Some(&first), "playback should advance");
    h.render().save("trim-video-playing");
    activate(&mut h, Role::Button, "Pause trim preview");
    control(&mut h, Role::Button, "Play trim preview");
    let paused = h.scene.images[1].clone().expect("paused sample");
    for _ in 0..6 {
        step(&mut h);
    }
    assert!(h.scene.images[1].as_ref() == Some(&paused), "pause must hold the sample");
    assert_range(&mut h, 0.3, 0.8);

    activate(&mut h, Role::Button, "Discard all changes");
    settle(&mut h);
    assert_range(&mut h, 0., 0.);
    let timeline = image_rect(&h, Layer::Compartment, 0).unwrap();
    click(&mut h, timeline.center());
    assert!(image_rect(&h, Layer::Surface, 1).is_some());
    assert_range(&mut h, 0., 0.);
    activate(&mut h, Role::Tab, "Compress");
    assert!(h.scene.images.iter().all(Option::is_none), "changing tabs releases both trim slots");
    assert!(std::fs::read(path).unwrap() == original.as_slice(), "the source remains unchanged");
}

#[test]
fn image_categories_keep_the_resize_mode_stable_and_output_available() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Still image.png");
    let original = include_bytes!("../../../xtask/fixtures/photo.png");
    std::fs::write(&path, original).unwrap();
    let backend =
        EngineBackend::new(Config { paths: Some(Paths::rooted(root.path().join("state"))), no_plugins: true });
    backend.handle().set_work_area(1920, 1080);
    let mut h = Harness::new(Box::new(backend), (1080., 640.), 1.0).unwrap();
    h.ui.set_maximized(true);
    h.ui.set_reduced_motion(true);
    h.ui.open_paths(vec![path.clone()]);
    until(&mut h, "image", |h| {
        h.ui.cells().get(0).is_some_and(|cell| matches!(cell.state(), CellState::Done | CellState::Settled))
    });
    let center = h.ui.content_rect().center();
    click(&mut h, center);
    settle(&mut h);
    h.render().save("image-compress");
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    activate(&mut h, Role::RadioButton, "JPEG");
    settle(&mut h);
    control(&mut h, Role::Button, "Save JPEG");
    h.render().save("image-convert");
    activate(&mut h, Role::Button, "Discard all changes");
    settle(&mut h);
    assert!(!h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.role() == Role::Tab && n.label() == Some("Trim")));
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    let percent = control(&mut h, Role::RadioButton, "Percent");
    click(&mut h, percent);
    settle(&mut h);
    assert_eq!(percent, control(&mut h, Role::RadioButton, "Percent"));
    h.render().save("image-resize");
    activate(&mut h, Role::Button, "720p");
    settle(&mut h);
    let dimensions =
        |h: &Harness, text: &str| h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.value() == Some(text));
    until(&mut h, "smaller-only limit", |h| dimensions(h, "160 × 120 px · Smaller only"));
    until(&mut h, "uncropped resize preview", |h| image_rect(h, Layer::Surface, 1).is_some());
    let full = image_rect(&h, Layer::Surface, 1).unwrap();
    assert!((full.w / full.h - 4. / 3.).abs() < 0.01);
    h.render().save("image-preset");
    let crop = |h: &Harness| {
        h.scene.layer(Layer::Content).iter().find_map(|p| {
            let [x, y, w, height] = p.rect;
            (p.kind == kind::RECT && p.p0[1] > 0. && w <= full.w && height <= full.h && height > 50.)
                .then(|| Rect::new(x, y, w, height))
        })
    };
    assert_eq!(crop(&h), None);
    activate(&mut h, Role::RadioButton, "Crop");
    settle(&mut h);
    let keep = crop(&h).expect("Crop shows the kept area");
    assert!((keep.w / keep.h - 16. / 9.).abs() < 0.01);
    assert!((keep.center().y - full.center().y).abs() <= 1.);
    assert_eq!(image_rect(&h, Layer::Surface, 1), Some(full));
    h.render().save("image-crop");
    activate(&mut h, Role::Button, "Square");
    settle(&mut h);
    let keep = crop(&h).unwrap();
    assert!((keep.w - keep.h).abs() <= 1.);
    assert!((keep.center().x - full.center().x).abs() <= 1.);
    activate(&mut h, Role::RadioButton, "Fit");
    activate(&mut h, Role::Button, "720p");
    settle(&mut h);
    assert_eq!(crop(&h), None);
    activate(&mut h, Role::SpinButton, "WIDTH");
    step(&mut h);
    h.render().save("image-width-selected");
    h.ui.text_input("80");
    step(&mut h);
    assert!(dimensions(&h, "160 × 120 → 80 × 60 px"));
    h.render().save("image-width-typed");
    h.ui.key(Key::Escape, true);
    step(&mut h);
    assert!(dimensions(&h, "160 × 120 px · Smaller only"));
    activate(&mut h, Role::SpinButton, "WIDTH");
    h.ui.text_input("80");
    h.ui.key(Key::Enter, true);
    settle(&mut h);
    assert!(dimensions(&h, "160 × 120 → 80 × 60 px"));
    let output = control(&mut h, Role::SpinButton, "OUTPUT");
    let check_output = |h: &mut Harness, expected: &str, hint: &str| {
        let nodes = h.ui.accessibility_tree().nodes;
        let item = nodes.iter().find(|(_, n)| n.label() == Some("OUTPUT")).unwrap();
        assert_eq!(item.1.value(), Some(expected));
        assert!(item.1.description().unwrap().contains(hint));
        assert!(!nodes.iter().any(|(_, n)| n.role() == Role::Menu));
    };
    check_output(&mut h, "Beside", "switch to Overwrite");
    h.ui.pointer_moved(output);
    step(&mut h);
    h.render().save("image-output-beside");
    click(&mut h, output);
    check_output(&mut h, "Overwrite", "replace the original");
    step(&mut h);
    h.render().save("image-output");
    click(&mut h, output);
    check_output(&mut h, "Beside", "switch to Overwrite");
    activate(&mut h, Role::Tab, "Advanced");
    settle(&mut h);
    h.render().save("image-advanced");
    assert_eq!(output, control(&mut h, Role::SpinButton, "OUTPUT"));
    activate(&mut h, Role::Button, "Discard all changes");
    settle(&mut h);
    assert!(!h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.label() == Some("Apply")));
    assert_eq!(std::fs::read(path).unwrap().as_slice(), original);
}

fn open_file(path: &std::path::Path) -> Harness {
    open_with_auto_start(path, true)
}

fn open_with_auto_start(path: &std::path::Path, auto_start: bool) -> Harness {
    let paths = Paths::rooted(path.parent().unwrap().join("state"));
    if !auto_start {
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(paths.config_file(), "[output]\nauto_start = false\nfolder = 'Exports'\n").unwrap();
    }
    let backend = EngineBackend::new(Config { paths: Some(paths), no_plugins: true });
    backend.handle().set_work_area(1920, 1080);
    let mut h = Harness::new(Box::new(backend), (920., 720.), 1.0).unwrap();
    h.ui.set_maximized(true);
    h.ui.set_reduced_motion(true);
    h.ui.open_paths(vec![path.into()]);
    until(&mut h, "file", |h| {
        h.ui.cells().get(0).is_some_and(|cell| {
            if auto_start {
                matches!(cell.state(), CellState::Done | CellState::Settled)
            } else {
                cell.state() == CellState::Queued
            }
        })
    });
    let center = h.ui.content_rect().center();
    click(&mut h, center);
    settle(&mut h);
    h
}

#[test]
fn gif_trim_uses_centiseconds_and_shows_the_animation() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Two colors.gif");
    // Two one-pixel frames, half a second each. The LZW payloads select alternating palette entries.
    let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\xff\0\0\0\0\xff".to_vec();
    for pixel in [0x44, 0x4c] {
        gif.extend_from_slice(b"!\xf9\x04\x04\x32\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02");
        gif.extend_from_slice(&[pixel, 1, 0]);
    }
    gif.push(0x3b);
    std::fs::write(&path, &gif).unwrap();
    let mut h = open_file(&path);
    activate(&mut h, Role::Tab, "Trim");
    settle(&mut h);
    until(&mut h, "GIF filmstrip", |h| image_rect(h, Layer::Compartment, 0).is_some());
    control(&mut h, Role::Button, "Play trim preview");
    drag_handle(&mut h, true, 0.15);
    drag_handle(&mut h, false, 0.85);
    assert_range(&mut h, 0.15, 0.85);
    until(&mut h, "GIF frame", |h| image_rect(h, Layer::Surface, 1).is_some());
    h.render().save("gif-trim");
    activate(&mut h, Role::Button, "Discard all changes");
    settle(&mut h);
    assert_range(&mut h, 0., 0.);
    assert_eq!(std::fs::read(path).unwrap(), gif);
}

#[test]
fn portrait_gif_plays_the_saved_crop_and_returns_to_the_source_for_edits() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Landscape.lighter.mp4");
    let original = include_bytes!("../../../xtask/fixtures/clip.mp4");
    std::fs::write(&path, original).unwrap();
    let mut h = open_with_auto_start(&path, false);
    activate(&mut h, Role::Tab, "Convert");
    until(&mut h, "source on Convert", |h| h.scene.images[1].is_some());
    let source = h.scene.images[1].clone().unwrap();
    assert!(source.width > source.height);
    h.render().save("video-ready");
    activate(&mut h, Role::RadioButton, "GIF");
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::Button, "Portrait");
    settle(&mut h);
    assert_eq!(h.ui.status_text(), "Unsaved changes");
    h.render().save("video-portrait");
    activate(&mut h, Role::Button, "Save GIF");
    wait_for_output(&mut h, "Landscape.lighter.gif");
    let gif = std::fs::read(root.path().join("Exports/Landscape.lighter.gif")).unwrap();
    assert_eq!(codec_images::display::dimensions(&gif), Some((68, 120)));
    until(&mut h, "portrait output", |h| h.scene.images[1].as_ref().is_some_and(|p| p.width == 68 && p.height == 120));
    let first = h.scene.images[1].clone().unwrap();
    h.step_to(h.now + 0.6);
    assert!(h.scene.images[1].as_ref() == Some(&first), "reduced motion holds the first frame");
    h.ui.set_reduced_motion(false);
    until(&mut h, "animated output", |h| h.scene.images[1].as_ref().is_some_and(|p| p.width == 68 && p != &first));
    let rect = image_rect(&h, Layer::Surface, 1).unwrap();
    assert!((rect.w / rect.h - 68. / 120.).abs() < 0.01);
    h.render().save("video-portrait-saved");
    h.ui.pointer_moved(h.ui.content_rect().center());
    assert!(h.ui.key(Key::Space, true));
    until(&mut h, "compare to GIF", |h| image_rect(h, Layer::Loupe, 1).is_some());
    settle(&mut h);
    let before = image_rect(&h, Layer::Loupe, 0).unwrap();
    let after = image_rect(&h, Layer::Loupe, 1).unwrap();
    assert!((before.w / before.h - 160. / 120.).abs() < 0.01);
    assert!((after.w / after.h - 68. / 120.).abs() < 0.01);
    assert!((before.center().x - after.center().x).abs() < 1.);
    h.render().save("video-portrait-compare");
    assert!(h.ui.key(Key::Space, false));
    settle(&mut h);
    activate(&mut h, Role::Button, "Square");
    settle(&mut h);
    assert!(h.scene.images[1].as_ref() == Some(&source), "new edits must use the original frame");
    assert_eq!(std::fs::read(path).unwrap().as_slice(), original);
}

#[test]
fn mp4_then_gif_keeps_each_export_and_previews_the_original() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Short clip.mp4");
    let original = include_bytes!("../../../xtask/fixtures/clip.mp4");
    std::fs::write(&path, original).unwrap();
    let mut h = open_file(&path);
    let has_text = |h: &Harness, text: &str| {
        h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.value().is_some_and(|s| s.contains(text)))
    };
    let open_result = |h: &mut Harness| {
        activate(h, Role::Button, "Open result");
        h.ui.take_actions()
            .into_iter()
            .find_map(|a| match a {
                UiAction::OpenFile(path) => Some(path),
                _ => None,
            })
            .expect("result opens the committed path")
    };
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    activate(&mut h, Role::RadioButton, "MP4");
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::RadioButton, "Percent");
    until(&mut h, "original dimensions", |h| has_text(h, "160 × 120 → 96 × 72 px"));
    settle(&mut h);
    h.render().save("video-resize");
    activate(&mut h, Role::Button, "Save MP4");
    until(&mut h, "resized MP4", |h| has_text(h, "96 × 72 px") && has_text(h, "Saved, Short clip.lighter"));
    wait_for_button(&mut h, "Save another");
    let mp4 = open_result(&mut h);
    assert_eq!(mp4.extension().unwrap(), "mp4");
    let first = std::fs::read(&mp4).unwrap();
    assert_eq!(&first[4..8], b"ftyp");

    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    activate(&mut h, Role::RadioButton, "GIF");
    settle(&mut h);
    control(&mut h, Role::Button, "Save GIF");
    let nodes = h.ui.accessibility_tree().nodes;
    assert!(!nodes.iter().any(|(_, n)| n.label() == Some("OUTPUT")));
    assert!(nodes.iter().any(|(_, n)| n.label() == Some("Save GIF")
        && n.description().is_some_and(|s| s.contains("GIF · Silent") && s.ends_with("New copy"))));
    assert_eq!(open_result(&mut h), mp4, "draft format is not a saved result");
    assert_eq!(h.ui.status_text(), "Unsaved changes");
    h.render().save("video-gif-pending");
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::Button, "Square");
    settle(&mut h);
    assert!(has_text(&h, "120 × 120 px"));
    until(&mut h, "original video frame", |h| image_rect(h, Layer::Surface, 1).is_some());
    h.render().save("video-square");
    h.ui.set_size((400., 820.), 1.);
    h.resize((400, 820));
    settle(&mut h);
    for label in ["Square", "Save GIF"] {
        let p = control(&mut h, Role::Button, label);
        assert!((0.0..400.).contains(&p.x) && (0.0..820.).contains(&p.y), "{label} at {p:?}");
    }
    h.render().save("video-square-narrow");
    h.ui.set_size((920., 720.), 1.);
    h.resize((920, 720));
    settle(&mut h);
    activate(&mut h, Role::Button, "Save GIF");
    until(&mut h, "GIF", |h| has_text(h, "Saved, Short clip.lighter.gif"));
    wait_for_button(&mut h, "Save another");
    // The engine sends the batch totals separately from the per-file result.
    until(&mut h, "completed batch", |h| h.ui.status_text().starts_with("Done"));
    h.render().save("video-gif-saved");
    let gif = open_result(&mut h);
    let animation = std::fs::read(&gif).unwrap();
    assert_eq!(&animation[..6], b"GIF89a");
    assert_eq!(&animation[6..10], &[120, 0, 120, 0]);

    activate(&mut h, Role::Button, "Save another");
    until(&mut h, "numbered duplicate", |h| has_text(h, "Saved, Short clip.lighter (2).gif"));
    settle(&mut h);
    h.render().save("video-gif-numbered");
    let second = open_result(&mut h);
    assert_ne!(gif, second);
    assert!(second.exists());
    assert_eq!(std::fs::read(&gif).unwrap(), animation);
    assert_eq!(std::fs::read(&mp4).unwrap(), first);
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), original);
}

#[test]
fn image_conversion_waits_for_apply_and_opens_the_converted_copy() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Portrait.png");
    let original = include_bytes!("../../../xtask/fixtures/photo.png");
    std::fs::write(&path, original).unwrap();
    let mut h = open_file(&path);
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    activate(&mut h, Role::RadioButton, "JPEG");
    settle(&mut h);
    let output = root.path().join("Portrait.lighter.jpg");
    assert!(!output.exists());
    activate(&mut h, Role::Button, "Save JPEG");
    until(&mut h, "JPEG result", |h| {
        output.exists() && h.ui.cells().get(0).is_some_and(|cell| cell.state() == CellState::Done)
    });
    settle(&mut h);
    assert!(std::fs::read(&output).unwrap().starts_with(&[0xff, 0xd8, 0xff]));
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), original);
    activate(&mut h, Role::Button, "Open result");
    assert!(h.ui.take_actions().contains(&UiAction::OpenFile(output.clone())));
    let first = std::fs::read(&output).unwrap();
    let use_copy = control(&mut h, Role::Button, "Use result");
    h.ui.pointer_moved(use_copy);
    step(&mut h);
    h.render().save("use-result-hover");
    click(&mut h, use_copy);
    until(&mut h, "saved JPEG as an input", |h| {
        h.ui.cells().len() == 2
            && h.ui
                .accessibility_tree()
                .nodes
                .iter()
                .any(|(_, n)| n.label().is_some_and(|s| s.starts_with("FILE") && s.ends_with("Portrait.lighter.jpg")))
    });
    settle(&mut h);
    control(&mut h, Role::Button, "Start");
    until(&mut h, "JPEG preview", |h| {
        h.scene.layer(Layer::Surface).iter().filter(|p| p.kind == kind::IMAGE).count() == 2
    });
    assert!(!h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.label() == Some("OUTPUT")));
    h.render().save("use-result-ready");
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::Button, "Square");
    settle(&mut h);
    activate(&mut h, Role::Button, "Resize");
    wait_for_output(&mut h, "Portrait.lighter (2).jpg");
    let next = std::fs::read(root.path().join("Portrait.lighter (2).jpg")).unwrap();
    assert_eq!(codec_images::display::dimensions(&next), Some((120, 120)));
    assert_eq!(std::fs::read(&output).unwrap(), first);
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), original);
}

#[test]
fn add_files_from_the_toolbar_keeps_the_current_selection_and_edits() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("First.png");
    let second = root.path().join("Second.png");
    let image = include_bytes!("../../../xtask/fixtures/photo.png");
    std::fs::write(&first, image).unwrap();
    std::fs::write(&second, image).unwrap();
    let mut h = open_file(&first);
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::Button, "Square");
    settle(&mut h);
    let add = control(&mut h, Role::Button, "Add files");
    h.ui.pointer_moved(add);
    step(&mut h);
    h.render().save("add-files");
    click(&mut h, add);
    assert!(h.ui.take_actions().contains(&UiAction::OpenPicker));
    h.ui.picked(Vec::new());
    step(&mut h);
    control(&mut h, Role::Button, "Resize");
    activate(&mut h, Role::Button, "Add files");
    assert!(h.ui.take_actions().contains(&UiAction::OpenPicker));
    h.ui.picked(vec![second.clone()]);
    until(&mut h, "two images", |h| {
        h.ui.cells().get(1).is_some_and(|cell| matches!(cell.state(), CellState::Done | CellState::Settled))
    });
    settle(&mut h);
    control(&mut h, Role::Button, "Resize");
    assert!(h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.label() == Some("FILE · First.png")));
    h.render().save("add-files-keeps-edits");
    assert_eq!(std::fs::read(first).unwrap(), image);
    assert_eq!(std::fs::read(second).unwrap(), image);
}

fn wait_for_pages(h: &mut Harness) {
    until(h, "editable PDF range", |h| {
        h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.role() == Role::TextInput && n.label() == Some("Pages"))
    });
    settle(h);
}

fn wait_for_output(h: &mut Harness, name: &str) {
    until(h, name, |h| {
        let nodes = h.ui.accessibility_tree().nodes;
        if let Some((_, error)) = nodes.iter().find(|(_, n)| n.label() == Some("Copy error message")) {
            panic!("export {name} failed: {:?}", error.description());
        }
        nodes.iter().any(|(_, n)| n.value().is_some_and(|s| s.starts_with("Saved, ") && s.contains(name)))
    });
    settle(h);
}

fn enter_pages(h: &mut Harness, pages: &str) {
    activate(h, Role::TextInput, "Pages");
    h.ui.text_input(pages);
    h.ui.key(Key::Enter, true);
    settle(h);
}

#[test]
fn toolbar_start_uses_the_pending_format_and_dimensions() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("First.png");
    let original = include_bytes!("../../../xtask/fixtures/photo.png");
    std::fs::write(&path, original).unwrap();
    let mut h = open_with_auto_start(&path, false);
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    activate(&mut h, Role::RadioButton, "JPEG");
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::Button, "Square");
    settle(&mut h);
    until(&mut h, "source preview before the first run", |h| image_rect(h, Layer::Surface, 1).is_some());
    activate(&mut h, Role::Button, "Apply pending edits and start all waiting or stopped files.");
    wait_for_output(&mut h, "First.lighter.jpg");
    let folder = root.path().join("Exports");
    let output = std::fs::read(folder.join("First.lighter.jpg")).unwrap();
    assert_eq!(codec_images::display::dimensions(&output), Some((120, 120)));
    assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), original);
}

#[test]
fn manual_pdf_save_rejects_invalid_pages_and_compresses_the_rendered_image() {
    use codec_docs::pdf::pages::{PdfPageImage, write_images_pdf_pages};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Brochure.pdf");
    let photo =
        codec_images::display::decode_for_display(include_bytes!("../../../xtask/fixtures/photo.png"), "png").unwrap();
    write_images_pdf_pages(
        &[
            PdfPageImage { width: 32, height: 64, rgba: vec![255; 32 * 64 * 4] },
            PdfPageImage { width: photo.width(), height: photo.height(), rgba: photo.into_raw() },
        ],
        &path,
        &lighter_plugin_sdk::NullSink,
    )
    .unwrap();
    let source = std::fs::read(&path).unwrap();
    let mut h = open_with_auto_start(&path, false);
    activate(&mut h, Role::Tab, "Convert");
    wait_for_pages(&mut h);
    until(&mut h, "portrait page 1 preview", |h| image_rect(h, Layer::Surface, 1).is_some_and(|r| r.h > r.w));
    activate(&mut h, Role::Button, "JPEG");
    enter_pages(&mut h, "3");
    let nodes = h.ui.accessibility_tree().nodes;
    assert!(nodes.iter().any(|(_, n)| n.value().is_some_and(|s| s.contains("Choose pages from 1 to 2"))));
    assert!(!nodes.iter().any(|(_, n)| n.label() == Some("Save JPEG") && !n.is_disabled()));
    h.render().save("pdf-invalid-page");
    assert!(image_rect(&h, Layer::Surface, 1).is_none(), "invalid page should not show a stale preview");
    assert!(!h.ui.has_previews(), "invalid pages must also clear the grid thumbnail");
    activate(&mut h, Role::Button, "Discard all changes");
    wait_for_pages(&mut h);
    assert!(
        h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.value().is_some_and(|s| s.contains("All 2 pages → PDF")))
    );
    activate(&mut h, Role::Button, "JPEG");
    enter_pages(&mut h, "2");
    activate(&mut h, Role::Tab, "Compress");
    settle(&mut h);
    activate(&mut h, Role::SpinButton, "DPI");
    h.ui.text_input("72");
    step(&mut h);
    assert!(
        h.ui.accessibility_tree()
            .nodes
            .iter()
            .any(|(_, n)| n.value().is_some_and(|s| s.contains("JPEG · 72 DPI · Balanced")))
    );
    h.ui.key(Key::Enter, true);
    until(&mut h, "landscape page 2 preview", |h| image_rect(h, Layer::Surface, 1).is_some_and(|r| r.w > r.h));
    settle(&mut h);
    h.render().save("pdf-manual-save");
    let out = root.path().join("Exports");
    assert!(!out.exists());
    activate(&mut h, Role::Button, "Save JPEG");
    wait_for_output(&mut h, "Brochure - page 02.jpg");
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
    let first_path = out.join("Brochure - page 02.jpg");
    let first = std::fs::read(&first_path).unwrap();
    activate(&mut h, Role::SpinButton, "INTENSITY");
    activate(&mut h, Role::SpinButton, "MAX SIZE");
    h.ui.text_input("5 KB");
    h.ui.key(Key::Enter, true);
    settle(&mut h);
    assert!(h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.label() == Some("Save JPEG")
        && n.description().is_some_and(|s| s.contains("Aggressive")
            && s.contains("KB per file")
            && s.contains("May reduce dimensions")
            && s.ends_with("New copy in Exports"))));
    h.render().save("pdf-target-size");
    activate(&mut h, Role::Button, "Save JPEG");
    wait_for_output(&mut h, "Brochure - page 02 (2).jpg");
    h.render().save("pdf-target-saved");
    let second = std::fs::read(out.join("Brochure - page 02 (2).jpg")).unwrap();
    assert_eq!(codec_images::display::dimensions(&first), Some((160, 120)));
    assert!(codec_images::display::dimensions(&second).is_some());
    if let Some(dir) = std::env::var_os("LIGHTER_UI_SHOTS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::write(dir.join("balanced.jpg"), &first).unwrap();
        std::fs::write(dir.join("aggressive.jpg"), &second).unwrap();
    }
    assert!(
        second.len() <= 5000 && second.len() < first.len(),
        "5 KB target {} vs Balanced {} bytes",
        second.len(),
        first.len()
    );
    assert_eq!(std::fs::read(&first_path).unwrap(), first);
    assert_eq!(std::fs::read(&path).unwrap(), source);
    activate(&mut h, Role::Button, "Use result");
    wait_for_button(&mut h, "Start");
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::Button, "Square");
    settle(&mut h);
    activate(&mut h, Role::Button, "Resize");
    wait_for_output(&mut h, "Brochure - page 02 (2).lighter.jpg");
    assert!(!out.join("Exports").exists());
}

#[test]
fn select_convert_and_compress_in_one_save_from_any_pdf_tab() {
    use codec_docs::pdf::pages::{PdfPageImage, write_images_pdf_pages};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Guide.pdf");
    let page =
        |width, height, color: [u8; 4]| PdfPageImage { width, height, rgba: color.repeat((width * height) as usize) };
    write_images_pdf_pages(
        &[page(144, 216, [180, 40, 60, 255]), page(288, 144, [40, 90, 180, 255]), page(216, 144, [50, 160, 60, 255])],
        &path,
        &lighter_plugin_sdk::NullSink,
    )
    .unwrap();
    let original = std::fs::read(&path).unwrap();
    let mut h = open_file(&path);
    activate(&mut h, Role::Tab, "Pages");
    wait_for_pages(&mut h);
    enter_pages(&mut h, "2-2");
    until(&mut h, "selected landscape preview", |h| image_rect(h, Layer::Surface, 1).is_some_and(|r| r.w > r.h));
    control(&mut h, Role::Button, "Save PDF");
    h.render().save("pdf-page-two");
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    activate(&mut h, Role::Button, "JPEG");
    settle(&mut h);
    control(&mut h, Role::Button, "Save JPEG");
    h.render().save("pdf-to-jpeg");
    activate(&mut h, Role::Tab, "Compress");
    settle(&mut h);
    activate(&mut h, Role::SpinButton, "INTENSITY");
    activate(&mut h, Role::SpinButton, "DPI");
    h.ui.text_input("72");
    h.ui.key(Key::Enter, true);
    settle(&mut h);
    assert!(
        h.ui.accessibility_tree()
            .nodes
            .iter()
            .any(|(_, n)| { n.value().is_some_and(|s| s.contains("Page 2 of 3 → JPEG · 72 DPI · Aggressive")) })
    );
    h.render().save("pdf-compress-jpeg");
    let save = control(&mut h, Role::Button, "Save JPEG");
    h.ui.pointer_moved(save);
    step(&mut h);
    assert!(h.ui.accessibility_tree().nodes.iter().any(|(_, n)| {
        n.label() == Some("Save JPEG") && n.description() == Some("Page 2 of 3 → JPEG · 72 DPI · Aggressive · New copy")
    }));
    h.render().save("pdf-save-hover");
    click(&mut h, save);
    wait_for_output(&mut h, "Guide - page 02.jpg");
    h.render().save("pdf-saved-jpeg");
    let jpg = root.path().join("Guide - page 02.jpg");
    let bytes = std::fs::read(&jpg).unwrap();
    assert!(bytes.starts_with(&[0xff, 0xd8, 0xff]));
    assert_eq!(codec_images::display::dimensions(&bytes), Some((288, 144)));
    for name in ["Guide - page 01.jpg", "Guide - page 03.jpg", "Guide - selection.pdf", "Guide.lighter (2).pdf"] {
        assert!(!root.path().join(name).exists(), "unexpected {name}");
    }
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    activate(&mut h, Role::Button, "PDF");
    enter_pages(&mut h, "1");
    activate(&mut h, Role::Button, "Save PDF");
    wait_for_output(&mut h, "Guide - selection.pdf");
    let pdf = root.path().join("Guide - selection.pdf");
    assert!(std::fs::read(&pdf).unwrap().starts_with(b"%PDF-"));
    assert_eq!(std::fs::read(jpg).unwrap(), bytes);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    activate(&mut h, Role::Button, "JPEG");
    enter_pages(&mut h, "1,3");
    activate(&mut h, Role::Button, "Save JPEG");
    wait_for_output(&mut h, "Guide - page 01.jpg");
    assert!(root.path().join("Guide - page 03.jpg").exists());
    until(&mut h, "source thumbnail for the page set", |h| h.ui.has_previews());
    h.render().save("pdf-multiple-results");
    activate(&mut h, Role::Button, "Use result");
    until(&mut h, "two selected JPEGs", |h| {
        h.ui.cells().len() == 3
            && h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.role() == Role::Tab && n.label() == Some("Resize"))
    });
    settle(&mut h);
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    h.render().save("pdf-images-selected");
    assert!(
        h.scene.layer(Layer::Surface).iter().any(|p| p.kind == kind::IMAGE && p.rect[0] < 10.),
        "the source PDF should stay visible beside the editable copies"
    );
    activate(&mut h, Role::Button, "Square");
    settle(&mut h);
    assert!(h.ui.accessibility_tree().nodes.iter().any(|(_, n)| {
        n.label() == Some("Apply")
            && n.description().is_some_and(|s| s.starts_with("2 files · Crop") && s.ends_with("New copies"))
    }));
    activate(&mut h, Role::Button, "Apply");
    until(&mut h, "both cropped images", |h| {
        h.ui.accessibility_tree().nodes.iter().any(|(_, n)| {
            n.label() == Some("Use saved results") && n.description() == Some("Edit 2 saved files in Lighter")
        })
    });
    settle(&mut h);
    h.render().save("batch-resized");
    for name in ["Guide - page 01.lighter.jpg", "Guide - page 03.lighter.jpg"] {
        let pixels = std::fs::read(root.path().join(name)).unwrap();
        assert_eq!(codec_images::display::dimensions(&pixels), Some((144, 144)));
    }
    activate(&mut h, Role::Button, "Use saved results");
    until(&mut h, "one selection for both saved images", |h| h.ui.cells().len() == 5);
    wait_for_button(&mut h, "Start");
    settle(&mut h);
    h.render().save("batch-reused");
    for action in h.ui.take_actions() {
        assert!(
            matches!(action, UiAction::SetCursor(_) | UiAction::SetMinInnerSize(_) | UiAction::SetBorderColor(_)),
            "unexpected prompt or external action: {action:?}"
        );
    }
    if let Some(dir) = std::env::var_os("LIGHTER_UI_SHOTS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::copy(&path, dir.join("original.pdf")).unwrap();
        std::fs::copy(&pdf, dir.join("first-page.pdf")).unwrap();
        std::fs::write(dir.join("second-page.jpg"), &bytes).unwrap();
    }
}

#[test]
fn edit_split_and_combine_pdf_ranges_from_the_file_tab() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Chapter One.pdf");
    let other = root.path().join("Chapter Two.pdf");
    let original = include_bytes!("../../../xtask/fixtures/document.pdf");
    std::fs::write(&path, original).unwrap();
    std::fs::write(&other, original).unwrap();
    let mut h = open_file(&path);
    activate(&mut h, Role::Tab, "Pages");
    wait_for_pages(&mut h);
    activate(&mut h, Role::TextInput, "Pages");
    h.ui.text_input("1");
    h.ui.set_modifiers(Modifiers { ctrl: true, ..Default::default() });
    h.ui.key(Key::Char('a'), true);
    h.ui.set_modifiers(Modifiers::default());
    step(&mut h);
    let range = |h: &Harness| {
        h.ui.accessibility_tree()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::TextInput && n.label() == Some("Pages"))
            .and_then(|(_, n)| n.value())
            .unwrap()
            .to_owned()
    };
    assert_eq!(range(&h), "1");
    h.ui.text_input("1,1");
    h.ui.key(Key::Enter, true);
    settle(&mut h);
    assert_eq!(range(&h), "1,1");
    activate(&mut h, Role::Button, "Split");
    settle(&mut h);
    h.render().save("document-split");
    activate(&mut h, Role::Button, "Save PDF");
    wait_for_output(&mut h, "Chapter One - part 01.pdf");
    for file in ["Chapter One - part 01.pdf", "Chapter One - part 02.pdf"] {
        assert!(root.path().join(file).is_file());
    }
    activate(&mut h, Role::Button, "Combine");
    settle(&mut h);
    activate(&mut h, Role::Button, "+ Add PDFs");
    assert!(h.ui.take_actions().contains(&UiAction::AddPdfs));
    h.ui.picked_pdfs(vec![other]);
    wait_for_button(&mut h, "Move up");
    activate(&mut h, Role::Button, "Move up");
    settle(&mut h);
    assert!(
        h.ui.accessibility_tree()
            .nodes
            .iter()
            .any(|(_, n)| n.value().is_some_and(|v| v.contains("3 pages combined") && v.contains("PDF 1 of 2")))
    );
    h.render().save("document-combine");
    activate(&mut h, Role::Button, "Save PDF");
    wait_for_output(&mut h, "Chapter One - combined.pdf");
    activate(&mut h, Role::Button, "More file actions");
    settle(&mut h);
    activate(&mut h, Role::MenuItem, "Copy path");
    let saved = root.path().join("Chapter One - combined.pdf");
    assert!(h.ui.take_actions().contains(&UiAction::CopyText(saved.to_string_lossy().to_string())));
    assert!(std::fs::read(saved).unwrap().starts_with(b"%PDF"));
    assert_eq!(std::fs::read(path).unwrap().as_slice(), original);
}

#[test]
fn convert_text_to_word_and_inspect_the_format_inventory() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Field notes.txt");
    let original = "Field notes\n\nA second paragraph.";
    std::fs::write(&path, original).unwrap();
    let mut h = open_file(&path);
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    activate(&mut h, Role::Button, "DOCX");
    settle(&mut h);
    h.render().save("document-convert");
    activate(&mut h, Role::Button, "Save DOCX");
    wait_for_output(&mut h, "Field notes.docx");
    assert!(std::fs::read(path.with_extension("docx")).unwrap().starts_with(b"PK"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    h.ui.command(Command::Settings);
    settle(&mut h);
    activate(&mut h, Role::Tab, "About");
    settle(&mut h);
    activate(&mut h, Role::Button, "List supported file types");
    settle(&mut h);
    let nodes = h.ui.accessibility_tree().nodes;
    let inventory = nodes
        .iter()
        .find(|(_, n)| n.label() == Some("Hide supported file types"))
        .unwrap()
        .1
        .description()
        .unwrap()
        .to_ascii_lowercase();
    for ext in ["png", "mp4", "docx", "txt"] {
        assert!(inventory.contains(ext), "{inventory}");
    }
    h.render().save("about-formats");
}

#[test]
fn vector_conversion_offers_only_supported_destinations_and_resize() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Art.SVG");
    std::fs::write(&path, r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100"><rect x="0" y="0" width="140" height="100" fill="red" /></svg>"#).unwrap();
    let mut h = open_file(&path);
    activate(&mut h, Role::Tab, "Convert");
    settle(&mut h);
    let nodes = h.ui.accessibility_tree().nodes;
    let options =
        nodes.iter().filter(|(_, n)| n.role() == Role::RadioButton).filter_map(|(_, n)| n.label()).collect::<Vec<_>>();
    assert_eq!(options, ["Auto", "Keep", "PNG", "GIF", "PDF"]);
    activate(&mut h, Role::RadioButton, "PNG");
    settle(&mut h);
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::RadioButton, "Crop");
    settle(&mut h);
    control(&mut h, Role::Button, "Save PNG");
}
