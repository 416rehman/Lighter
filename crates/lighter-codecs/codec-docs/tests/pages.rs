//! Real page selections through the bundled qpdf test host. Set LIGHTER_TOOLS_DIR
//! to the distribution tools directory to exercise the external tool.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use codec_docs::pdf::pages::{Source, combine, page_count, selected_count, split, write_images_pdf};
#[cfg(target_os = "windows")]
use codec_docs::pdf::render::{ImageFormat, pdf_to_images};
use common::{TestHost, qpdf_exe};
use lighter_plugin_sdk::{CodecError, NullSink, ProgressSink};
use lopdf::{Document, Object, dictionary};

/// Give each page a distinct width so the output's order can be read independently.
fn pdf(dir: &Path, name: &str, widths: &[i64]) -> PathBuf {
    let path = dir.join(name);
    let mut doc = Document::with_version("1.4");
    let pages = doc.new_object_id();
    let kids: Vec<Object> = widths
        .iter()
        .map(|&width| {
            doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => pages, "Resources" => dictionary! {},
                "MediaBox" => vec![0.into(), 0.into(), width.into(), 400.into()],
            })
            .into()
        })
        .collect();
    doc.objects.insert(pages, dictionary! { "Type" => "Pages", "Count" => kids.len() as i64, "Kids" => kids }.into());
    let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", root);
    doc.save(&path).unwrap();
    path
}

fn widths(path: &Path) -> Vec<i64> {
    let doc = Document::load(path).unwrap();
    doc.get_pages()
        .into_values()
        .map(|id| {
            let page = doc.get_object(id).unwrap().as_dict().unwrap();
            page.get(b"MediaBox").unwrap().as_array().unwrap()[2].as_i64().unwrap()
        })
        .collect()
}

#[test]
fn page_lists_are_ordered_bounded_and_unambiguous() {
    assert_eq!(selected_count("", 12).unwrap(), 12);
    assert_eq!(selected_count(" ALL ", 12).unwrap(), 12);
    assert_eq!(selected_count("5, 2 - 4, 1, 1", 5).unwrap(), 6);
    for invalid in ["0", "-1", "6", "1,,2", "1,", "2-1", "1-", "1-2-3", "--pages", "1:odd", "+1", "1.2", "all,3"] {
        assert!(selected_count(invalid, 5).is_err(), "{invalid}");
    }
    assert!(selected_count("", 0).is_err());
    assert!(selected_count("1-4294967295,1", u32::MAX).is_err());
}

#[test]
fn combine_honors_source_and_page_order_repeated_pages_and_name_collisions() {
    if qpdf_exe().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let a = pdf(dir.path(), "A file.pdf", &[101, 102, 103]);
    let b = pdf(dir.path(), "B 日本語.pdf", &[201, 202]);
    let original = fs::read(&a).unwrap();
    assert_eq!(page_count(&TestHost, &NullSink, &a).unwrap(), 3);
    let sources = [
        Source { path: b, pages: "2,1".into() },
        Source { path: a.clone(), pages: "2-3,1".into() },
        Source { path: a.clone(), pages: "1".into() },
    ];
    let out = combine(&TestHost, &NullSink, &sources, &a).unwrap();
    assert_eq!(out, dir.path().join("A file (2).pdf"));
    assert_eq!(widths(&out), [202, 201, 102, 103, 101, 101]);
    assert!(fs::metadata(&out).unwrap().len() > original.len() as u64);
    assert!(fs::read(&a).unwrap() == original);
    let one = combine(&TestHost, &NullSink, &sources[..1], &a).unwrap();
    assert_eq!(one, dir.path().join("A file (3).pdf"));
    assert_eq!(widths(&one), [202, 201]);
}

#[test]
fn split_exposes_only_complete_ranges_and_creates_one_file_per_page_on_request() {
    if qpdf_exe().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = pdf(dir.path(), "Book.pdf", &[100, 200, 300]);
    let target = dir.path().join("section");
    let mut edits = [("3, 1".into(), target.clone()), ("2-4".into(), target.clone())];
    assert!(split(&TestHost, &NullSink, &input, &edits).is_err());
    assert!(!target.with_extension("pdf").exists());
    edits[1].0 = "1-2".into();
    let out = split(&TestHost, &NullSink, &input, &edits).unwrap();
    assert_eq!(out, [target.with_extension("pdf"), dir.path().join("section (2).pdf")]);
    assert_eq!(widths(&out[0]), [300, 100]);
    assert_eq!(widths(&out[1]), [100, 200]);
    let pages = split(&TestHost, &NullSink, &input, &[]).unwrap();
    assert_eq!(pages.len(), 3);
    assert_eq!(pages[0], dir.path().join("Book - page 01.pdf"));
    for (i, file) in pages.iter().enumerate() {
        assert_eq!(widths(file), [100 * (i as i64 + 1)]);
    }
    assert_eq!(widths(&input), [100, 200, 300]);
    assert!(fs::read_dir(dir.path()).unwrap().all(|e| e.unwrap().path().is_file()));
}

#[test]
fn encrypted_damaged_and_cancelled_inputs_never_publish() {
    let Some(qpdf) = qpdf_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let plain = pdf(dir.path(), "book.pdf", &[100]);
    let perm_dir = tempfile::tempdir().unwrap();
    let perm_only = perm_dir.path().join("perm.pdf");
    let status =
        Command::new(&qpdf).args(["--encrypt", "", "owner", "256", "--"]).arg(&plain).arg(&perm_only).status().unwrap();
    assert!(status.success());
    assert_eq!(page_count(&TestHost, &NullSink, &perm_only).unwrap(), 1);
    let split_out = split(&TestHost, &NullSink, &perm_only, &[]).unwrap();
    assert_eq!(split_out.len(), 1);
    assert!(split_out[0].exists());

    let locked = dir.path().join("protected.pdf");
    let status = Command::new(qpdf)
        .args(["--encrypt", "user-secret", "owner", "256", "--"])
        .arg(&plain)
        .arg(&locked)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(matches!(page_count(&TestHost, &NullSink, &locked), Err(CodecError::Unsupported(_))));
    assert!(split(&TestHost, &NullSink, &locked, &[]).is_err());
    let broken = dir.path().join("broken.pdf");
    fs::write(&broken, b"%PDF-1.7\nBROKEN").unwrap();
    assert!(split(&TestHost, &NullSink, &broken, &[]).is_err());
    struct Cancel;
    impl ProgressSink for Cancel {
        fn progress(&self, _: u8) {}
        fn is_cancelled(&self) -> bool {
            true
        }
    }
    assert!(matches!(split(&TestHost, &Cancel, &plain, &[]), Err(CodecError::Cancelled)));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[test]
fn write_images_pdf_and_pdf_to_images_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let png_path = dir.path().join("alpha.png");
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, 64, 48);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let rgba: Vec<u8> =
            (0..(64 * 48)).flat_map(|i| [(i % 255) as u8, 120, 40, if i < 64 { 128 } else { 255 }]).collect();
        enc.write_header().unwrap().write_image_data(&rgba).unwrap();
    }
    fs::write(&png_path, png_bytes).unwrap();

    let jpg_path = dir.path().join("photo.jpg");
    let mut jpg_bytes = Vec::new();
    {
        let enc = jpeg_encoder::Encoder::new(&mut jpg_bytes, 90);
        let rgb: Vec<u8> = (0..(80 * 60)).flat_map(|i| [40, (i % 200) as u8, 180]).collect();
        enc.encode(&rgb, 80, 60, jpeg_encoder::ColorType::Rgb).unwrap();
    }
    fs::write(&jpg_path, jpg_bytes).unwrap();

    let pdf_path = dir.path().join("combined.pdf");
    let out_pdf = write_images_pdf(&[png_path, jpg_path], &pdf_path, &NullSink).unwrap();
    assert_eq!(out_pdf, pdf_path);
    let doc = Document::load(&out_pdf).unwrap();
    assert_eq!(doc.get_pages().len(), 2);
    if qpdf_exe().is_some() {
        assert_eq!(page_count(&TestHost, &NullSink, &out_pdf).unwrap(), 2);
    }

    #[cfg(target_os = "windows")]
    {
        let png_dir = dir.path().join("out-png");
        let pngs = pdf_to_images(&TestHost, &NullSink, &out_pdf, &png_dir, ImageFormat::Png, 150).unwrap();
        assert_eq!(pngs.len(), 2);
        for p in &pngs {
            let bytes = fs::read(p).unwrap();
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "{} not PNG", p.display());
        }

        let jpg_dir = dir.path().join("out-jpg");
        let jpgs = pdf_to_images(&TestHost, &NullSink, &out_pdf, &jpg_dir, ImageFormat::Jpeg, 150).unwrap();
        assert_eq!(jpgs.len(), 2);
        for p in &jpgs {
            let bytes = fs::read(p).unwrap();
            assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]), "{} not JPEG", p.display());
        }

        if let Some(qpdf) = qpdf_exe() {
            let locked = dir.path().join("user-locked.pdf");
            let status = Command::new(&qpdf)
                .args(["--encrypt", "user-pw", "owner-pw", "256", "--"])
                .arg(&out_pdf)
                .arg(&locked)
                .status()
                .unwrap();
            assert!(status.success());
            let err = pdf_to_images(&TestHost, &NullSink, &locked, dir.path(), ImageFormat::Png, 150).unwrap_err();
            assert!(matches!(err, CodecError::Unsupported(_)), "{err:?}");
        }
    }
}
