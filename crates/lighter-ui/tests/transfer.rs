//! The real UI and engine, with native actions captured at the winit boundary. No OS clipboard
//! or pointer access is necessary. The protocol tests live beside each native implementation.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use lighter_core::paths::Paths;
use lighter_ui::backend::Waker;
use lighter_ui::cells::Outcome;
use lighter_ui::engine::{Config, EngineBackend};
use lighter_ui::layout::{Point, Rect};
use lighter_ui::platform::transfer::ClipboardContent;
use lighter_ui::raster::Raster;
use lighter_ui::render::{GpuContext, OFFSCREEN_FORMAT, Offscreen, Renderer, wait_idle};
use lighter_ui::scene::{Layer, Scene, kind};
use lighter_ui::text::TextSystem;
use lighter_ui::ui::{Key, Modifiers, Ui, UiAction, UiOptions};

fn ui(dir: &Path) -> Ui {
    let backend = EngineBackend::new(Config { paths: Some(Paths::rooted(dir.join("state"))), no_plugins: true });
    let mut ui = Ui::new(Box::new(backend), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
    ui.set_size((920.0, 336.0), 1.0);
    ui.update(0.0);
    ui
}

fn wait(ui: &mut Ui, start: Instant, mut ready: impl FnMut(&mut Ui) -> bool) {
    loop {
        ui.update(start.elapsed().as_secs_f64());
        if ready(ui) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(90), "engine deadline");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn shortcut_modifiers() -> Modifiers {
    Modifiers { ctrl: !cfg!(target_os = "macos"), logo: cfg!(target_os = "macos"), ..Default::default() }
}

#[test]
fn paste_shortcut_works_at_home_and_in_settings_without_stealing_plain_v() {
    let temp = tempfile::tempdir().unwrap();
    let mut ui = ui(temp.path());
    ui.set_maximized(true);
    ui.set_reduced_motion(true);
    for settings in [false, true] {
        if settings {
            ui.command(lighter_ui::ui::Command::Settings);
            wait(&mut ui, Instant::now(), |ui| ui.compartment_rect().is_some());
        }
        for (mods, key, should_paste) in [
            (Modifiers::default(), 'v', false),
            (Modifiers { alt: true, ..shortcut_modifiers() }, 'v', false),
            (shortcut_modifiers(), 'v', true),
            (shortcut_modifiers(), 'V', true),
        ] {
            ui.set_modifiers(mods);
            ui.key(Key::Char(key), true);
            ui.key(Key::Char(key), false);
            let reads = ui.take_actions().iter().filter(|a| matches!(a, UiAction::Paste)).count();
            assert_eq!(reads, usize::from(should_paste), "settings={settings}, key={key}, mods={mods:?}");
        }
    }
}

#[test]
fn paste_screenshot_round_trips_at_idle_without_accessing_the_system_clipboard() {
    use lighter_ui::platform::transfer::{ClipboardImage, ImageFormat};

    let temp = tempfile::tempdir().unwrap();
    let mut ui = ui(temp.path());
    let mut bytes = Vec::new();
    {
        let mut png = png::Encoder::new(&mut bytes, 128, 64);
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.write_header().unwrap().write_image_data(&[18, 25, 42, 255].repeat(128 * 64)).unwrap();
    }
    let screenshot = ClipboardContent::Image(ClipboardImage { format: ImageFormat::Png, bytes });
    let original = screenshot.fingerprint();
    ui.set_modifiers(shortcut_modifiers());
    assert!(ui.key(Key::Char('v'), true));
    assert!(ui.take_actions().contains(&UiAction::Paste));
    ui.paste(Ok(Some(screenshot)));
    // A second press during processing must not import a duplicate.
    ui.key(Key::Char('v'), true);
    assert!(!ui.take_actions().contains(&UiAction::Paste));
    wait(&mut ui, Instant::now(), |ui| {
        for action in ui.take_actions() {
            if let UiAction::WriteClipboard(ClipboardContent::Image(output), label, stamp) = action {
                assert_eq!(stamp, original);
                assert!(label.starts_with("Copied"));
                assert!(!output.bytes.is_empty());
                return true;
            }
        }
        false
    });
}

#[test]
fn paste_while_filtering_edits_the_field_instead_of_importing_content() {
    let temp = tempfile::tempdir().unwrap();
    let mut ui = ui(temp.path());
    ui.set_maximized(true);
    ui.set_reduced_motion(true);
    let path = temp.path().join("filter.json");
    fs::write(&path, "[    1,2,3  ]").unwrap();
    let start = Instant::now();
    ui.open_paths(vec![path.clone()]);
    wait(&mut ui, start, |ui| ui.cells().len() == 1);
    ui.set_modifiers(shortcut_modifiers());
    assert!(ui.key(Key::Char('k'), true));
    wait(&mut ui, start, |ui| ui.text_field().is_some_and(|f| !f.numeric));
    assert!(ui.key(Key::Char('v'), true));
    assert!(ui.take_actions().contains(&UiAction::Paste));
    ui.paste(Ok(Some(ClipboardContent::Text("[  1, 2 ]".into()))));
    ui.paste(Ok(Some(ClipboardContent::Files(vec![path]))));
    ui.update(start.elapsed().as_secs_f64());
    assert!(ui.accessibility_tree().nodes.iter().any(|(_, n)| n.value() == Some("[  1, 2 ]")));
    assert_eq!(ui.cells().len(), 1);
    assert!(!ui.take_actions().iter().any(|a| matches!(a, UiAction::WriteClipboard(..))));
}

#[test]
fn paste_text_document_returns_compressed_text_with_the_original_stamp() {
    let temp = tempfile::tempdir().unwrap();
    let mut ui = ui(temp.path());
    let pad = " ".repeat(512);
    let start = Instant::now();
    for (source, expected) in [
        (format!("[{pad}1, 2, 3]"), "[1,2,3]"),
        (format!("{{{pad}\"id\": 1}}\n{{\"id\": 2}}"), "{\"id\":1}\n{\"id\":2}"),
        (format!("<root>{pad}<item>café</item></root>"), "<root><item>café</item></root>"),
    ] {
        let input = ClipboardContent::Text(source);
        let original = input.fingerprint();
        ui.paste(Ok(Some(input)));
        wait(&mut ui, start, |ui| {
            for action in ui.take_actions() {
                if let UiAction::WriteClipboard(result, label, stamp) = action {
                    assert_eq!(result, ClipboardContent::Text(expected.into()));
                    assert_eq!(stamp, original);
                    assert!(label.starts_with("Copied"));
                    return true;
                }
            }
            false
        });
    }
}

#[test]
fn paste_paths_and_copied_folders_use_disk_outputs_without_replacing_the_clipboard() {
    let temp = tempfile::tempdir().unwrap();
    let mut ui = ui(temp.path());
    let folder = temp.path().join("資料 folder");
    fs::create_dir(&folder).unwrap();
    let a = temp.path().join("a file.json");
    let b = temp.path().join("b.json");
    let c = folder.join("inside.json");
    let source = format!("[{}1, 2]", " ".repeat(512));
    for file in [&a, &b, &c] {
        fs::write(file, &source).unwrap();
    }
    let text = format!("\"{}\"\r\n\"{}\"", a.display(), b.display());
    let start = Instant::now();
    for (input, count) in [(ClipboardContent::Text(text), 2), (ClipboardContent::Files(vec![folder]), 3)] {
        ui.paste(Ok(Some(input)));
        wait(&mut ui, start, |ui| {
            assert!(!ui.take_actions().iter().any(|a| matches!(a, UiAction::WriteClipboard(..))));
            ui.cells().len() == count
                && ui.cells().cells().iter().all(|cell| matches!(cell.outcome(), Outcome::Saved { .. }))
        });
    }
    for file in [&a, &b, &c] {
        assert_eq!(fs::read_to_string(file).unwrap(), source);
        assert_eq!(fs::read_to_string(file.with_extension("lighter.json")).unwrap(), "[1,2]");
    }
}

#[test]
fn paste_files_uses_memory_then_exports_real_compressed_references() {
    let temp = tempfile::tempdir().unwrap();
    let mut ui = ui(temp.path());
    let path = temp.path().join("numbers.json");
    let source = format!("[{}1,2,3]", " ".repeat(1024));
    fs::write(&path, &source).unwrap();
    ui.set_modifiers(shortcut_modifiers());
    assert!(ui.key(Key::Char('v'), true));
    assert!(ui.take_actions().contains(&UiAction::Paste));
    let clip = ClipboardContent::Files(vec![path.clone()]);
    let original = clip.fingerprint();
    let start = Instant::now();
    ui.paste(Ok(Some(clip)));
    wait(&mut ui, start, |ui| {
        for action in ui.take_actions() {
            if let UiAction::WriteClipboard(ClipboardContent::Files(files), label, stamp) = action {
                assert_eq!(stamp, original);
                assert!(label.starts_with("Copied"));
                assert_eq!(fs::read_to_string(&files[0]).unwrap(), "[1,2,3]");
                assert_ne!(files[0].parent(), path.parent());
                return true;
            }
        }
        false
    });
    ui.set_modifiers(Modifiers::default());
    ui.pointer_moved(Point::new(300.0, 160.0));
    ui.primary_button(true);
    ui.pointer_moved(Point::new(308.0, 160.0));
    wait(&mut ui, start, |ui| {
        for action in ui.take_actions() {
            if let UiAction::Export(files) = action {
                assert_eq!(fs::read_to_string(&files[0]).unwrap(), "[1,2,3]");
                assert_ne!(files[0].parent(), path.parent());
                return true;
            }
        }
        false
    });
    ui.primary_button(false);
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[test]
fn export_and_compare_a_completed_visual_file() {
    let temp = tempfile::tempdir().unwrap();
    let mut ui = ui(temp.path());
    let path = temp.path().join("test.svg");
    fs::write(&path, format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><!--{}--><rect width="40" height="20" fill="red"/></svg>"#, "remove".repeat(1000))).unwrap();
    let start = Instant::now();
    ui.open_paths(vec![path.clone()]);
    wait(&mut ui, start, |ui| ui.cells().get(0).is_some_and(|cell| matches!(cell.outcome(), Outcome::Saved { .. })));
    ui.pointer_moved(Point::new(300.0, 160.0));
    ui.primary_button(true);
    ui.pointer_moved(Point::new(308.0, 160.0));
    let paths = ui
        .take_actions()
        .into_iter()
        .find_map(|a| match a {
            UiAction::Export(p) => Some(p),
            _ => None,
        })
        .unwrap();
    assert_eq!(paths.len(), 1);
    assert!(fs::metadata(&paths[0]).unwrap().len() < fs::metadata(path).unwrap().len());
    ui.primary_button(false);
    assert!(ui.key(Key::Space, true));
    let mut scene = Scene::new();
    wait(&mut ui, start, |ui| {
        ui.build(&mut scene, (920, 336));
        scene.images.iter().all(Option::is_some)
    });
    for image in scene.images.iter().flatten() {
        assert_eq!(&image.rgba[..4], &[255, 0, 0, 255]);
    }
    ui.zoom_loupe(3.0);
    ui.build(&mut scene, (920, 336));
    let halves: Vec<_> = scene.layer(Layer::Loupe).iter().filter(|p| p.kind == kind::COLOR_IMAGE).collect();
    assert_eq!(halves.len(), 2);
    assert_eq!(halves[0].clip[2], halves[1].clip[0]);
    assert_eq!((halves[0].flags, halves[1].flags), (2, 3));
    assert!(ui.key(Key::Space, false));
    ui.update(start.elapsed().as_secs_f64() + 0.2);
    ui.build(&mut scene, (920, 336));
    assert!(scene.images.iter().all(Option::is_none));
}

#[test]
fn comparison_halves_have_distinct_colors_on_each_renderer() {
    let mut scene = Scene::new();
    scene.begin((80, 40), 1.0, 0.0, lighter_ui::scene::WindowShape::Os);
    let colors = [[255u8, 8, 0, 255], [5u8, 200, 220, 255]];
    for (side, rgba) in colors.iter().enumerate() {
        let image = lighter_ui::backend::Preview { width: 1, height: 1, rgba: rgba.as_slice().into() };
        scene.push_clip(Rect::new(40.0 * side as f32, 0.0, 40.0, 40.0));
        scene.color_image(side, &image, Rect::new(0.0, 0.0, 80.0, 40.0), side != 0, 1.0);
        scene.pop_clip();
    }
    let mut cpu = Raster::new();
    let frame = cpu.draw(&scene).unwrap();
    for (i, pixel) in frame.pixels.iter().enumerate() {
        let [r, g, b, a] = colors[i % 80 / 40];
        assert_eq!(pixel.to_le_bytes(), [b, g, r, a]);
    }
    if let Ok(gpu) = GpuContext::new() {
        let mut renderer = Renderer::new(&gpu, OFFSCREEN_FORMAT);
        let target = Offscreen::new(&gpu, 80, 40);
        renderer.draw(&gpu, &target.view, &scene, false);
        wait_idle(&gpu);
        let frame = target.read_premultiplied(&gpu).unwrap();
        for (i, pixel) in frame.chunks_exact(4).enumerate() {
            assert_eq!(pixel, colors[i % 80 / 40]);
        }
    }
}
