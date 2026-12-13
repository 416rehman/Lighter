//! Real page selections through the bundled qpdf test host. Set LIGHTER_TOOLS_DIR
//! to the distribution tools directory to exercise the external tool.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use codec_docs::pdf::pages::{Source, combine, page_count, selected_count, split};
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
    let locked = dir.path().join("protected.pdf");
    let status =
        Command::new(qpdf).args(["--encrypt", "", "owner", "256", "--"]).arg(&plain).arg(&locked).status().unwrap();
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
