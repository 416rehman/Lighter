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

    activate(&mut h, Role::Button, "Reset trim range");
    assert_range(&mut h, 0., 0.);
    assert!(image_rect(&h, Layer::Surface, 1).is_none());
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
    control(&mut h, Role::Button, "Convert");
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
    assert!(!h.ui.accessibility_tree().nodes.iter().any(|(_, n)| n.label() == Some("Recompress")));
    assert_eq!(std::fs::read(path).unwrap().as_slice(), original);
}

fn open_file(path: &std::path::Path) -> Harness {
    let backend = EngineBackend::new(Config {
        paths: Some(Paths::rooted(path.parent().unwrap().join("state"))),
        no_plugins: true,
    });
    backend.handle().set_work_area(1920, 1080);
    let mut h = Harness::new(Box::new(backend), (920., 720.), 1.0).unwrap();
    h.ui.set_maximized(true);
    h.ui.set_reduced_motion(true);
    h.ui.open_paths(vec![path.into()]);
    until(&mut h, "file", |h| {
        h.ui.cells().get(0).is_some_and(|cell| matches!(cell.state(), CellState::Done | CellState::Settled))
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
    activate(&mut h, Role::Button, "Reset trim range");
    assert_range(&mut h, 0., 0.);
    assert_eq!(std::fs::read(path).unwrap(), gif);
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
    let output = root.path().join("Portrait.min.jpg");
    assert!(!output.exists());
    activate(&mut h, Role::Button, "Convert");
    until(&mut h, "JPEG result", |h| {
        output.exists() && h.ui.cells().get(0).is_some_and(|cell| cell.state() == CellState::Done)
    });
    settle(&mut h);
    assert!(std::fs::read(&output).unwrap().starts_with(&[0xff, 0xd8, 0xff]));
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), original);
    activate(&mut h, Role::Button, "Open result");
    assert!(h.ui.take_actions().contains(&UiAction::OpenFile(output)));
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
    wait_for_button(&mut h, "Extract pages");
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
    activate(&mut h, Role::Button, "Split PDF");
    wait_for_button(&mut h, "Show files in folder");
    for file in ["Chapter One - part 01.pdf", "Chapter One - part 02.pdf"] {
        assert!(root.path().join(file).is_file());
    }
    activate(&mut h, Role::Button, "Combine");
    settle(&mut h);
    activate(&mut h, Role::Button, "+ Add PDFs");
    assert!(h.ui.take_actions().contains(&UiAction::AddPdfs));
    h.ui.picked_pdfs(vec![other]);
    wait_for_button(&mut h, "Combine PDFs");
    activate(&mut h, Role::Button, "Move up");
    settle(&mut h);
    assert!(
        h.ui.accessibility_tree()
            .nodes
            .iter()
            .any(|(_, n)| n.value().is_some_and(|v| v.contains("3 pages combined") && v.contains("PDF 1 of 2")))
    );
    h.render().save("document-combine");
    activate(&mut h, Role::Button, "Combine PDFs");
    wait_for_button(&mut h, "Copy path");
    activate(&mut h, Role::Button, "Copy path");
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
    activate(&mut h, Role::Button, "Convert a copy");
    wait_for_button(&mut h, "Copy path");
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
    assert_eq!(options, ["Auto", "Keep", "PNG", "GIF"]);
    activate(&mut h, Role::RadioButton, "PNG");
    settle(&mut h);
    activate(&mut h, Role::Tab, "Resize");
    settle(&mut h);
    activate(&mut h, Role::RadioButton, "Crop");
    settle(&mut h);
    control(&mut h, Role::Button, "Recompress");
}
