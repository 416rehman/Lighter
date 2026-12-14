mod common;

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use codec_docs::TXT;
use codec_docs::convert::{FORMATS, convert, supports};
use common::{TestHost, qpdf_exe};
use lighter_plugin_sdk::{CodecError, CodecPlugin, InputSource, NullSink, ProgressSink, ResolvedConfig, SNIFF_LEN};
use lighter_registry::Registry;
use lopdf::{Document, Stream, dictionary};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const SAMPLE: &str = "Café & <tags> 100%\nSecond line\x0cRésumé";

fn check_package(path: &Path, ext: &str) {
    let mut zip = ZipArchive::new(File::open(path).unwrap()).unwrap();
    let main = if ext == "docx" {
        assert!(zip.by_name("[Content_Types].xml").is_ok());
        assert!(zip.by_name("_rels/.rels").is_ok());
        "word/document.xml"
    } else {
        assert!(zip.by_name("META-INF/manifest.xml").is_ok());
        let file = zip.by_index(0).unwrap();
        assert_eq!(file.name().unwrap(), "mimetype");
        assert_eq!(file.compression(), CompressionMethod::Stored);
        assert_eq!(std::io::read_to_string(file).unwrap(), "application/vnd.oasis.opendocument.text");
        "content.xml"
    };
    let xml = std::io::read_to_string(zip.by_name(main).unwrap()).unwrap();
    assert!(xml.contains("&amp;") && xml.contains("&lt;tags&gt;"));
}

#[test]
fn all_twelve_conversions_preserve_text_and_page_breaks_without_overwriting() {
    let dir = tempfile::tempdir().unwrap();
    let txt = dir.path().join("原稿.txt");
    fs::write(&txt, SAMPLE).unwrap();
    for &from in FORMATS {
        let input = if from == "txt" {
            txt.clone()
        } else {
            convert(&TestHost, &NullSink, &txt, &txt.with_extension(from)).unwrap()
        };
        let source = fs::read(&input).unwrap();
        for &to in FORMATS {
            assert_eq!(supports(&format!(".{}", from.to_uppercase()), to), from != to);
            if from == to {
                continue;
            }
            let target = dir.path().join(format!("result.{to}"));
            fs::write(&target, b"already here").unwrap();
            let actual = convert(&TestHost, &NullSink, &input, &target).unwrap();
            assert_ne!(target, actual);
            assert_eq!(fs::read(&target).unwrap(), b"already here");
            assert!(fs::read(&input).unwrap() == source);
            match to {
                "docx" | "odt" => check_package(&actual, to),
                "pdf" => {
                    assert_eq!(Document::load(&actual).unwrap().get_pages().len(), 2);
                    if let Some(exe) = qpdf_exe() {
                        let result = Command::new(exe).arg("--check").arg(&actual).output().unwrap();
                        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
                    }
                    if let Some(exe) = std::env::var_os("LIGHTER_TEST_PDFTOTEXT") {
                        let result = Command::new(exe).args(["-enc", "UTF-8"]).arg(&actual).arg("-").output().unwrap();
                        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
                        let text = String::from_utf8(result.stdout).unwrap();
                        assert_eq!(
                            text.split_whitespace().collect::<Vec<_>>(),
                            SAMPLE.split_whitespace().collect::<Vec<_>>()
                        );
                    }
                }
                _ => {}
            }
            let export = if to == "txt" { actual } else { convert(&TestHost, &NullSink, &actual, &txt).unwrap() };
            assert_eq!(fs::read_to_string(export).unwrap(), SAMPLE, "{from} to {to}");
        }
    }
    assert!(fs::read_dir(dir.path()).unwrap().all(|f| f.unwrap().path().is_file()));
}

fn package(path: &Path, name: &str, content: &str) {
    let mut zip = ZipWriter::new(File::create(path).unwrap());
    zip.start_file(name, SimpleFileOptions::default()).unwrap();
    zip.write_all(content.as_bytes()).unwrap();
    zip.finish().unwrap();
}

#[test]
fn office_reader_visits_body_text_and_omits_deleted_content() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("word.docx");
    let output = input.with_extension("txt");
    package(
        &input,
        "word/document.xml",
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
    <w:body><w:p><w:r><w:t>Title</w:t></w:r></w:p>
    <w:p><w:pPr><w:tabs><w:tab w:val="left" w:pos="210"/></w:tabs><w:pageBreakBefore/></w:pPr>
    <w:r><w:t>&#x65E5;本語</w:t><w:tab/><w:br/><w:t xml:space="preserve">  ✓</w:t></w:r>
    <w:del><w:r><w:t>deleted</w:t></w:r></w:del></w:p></w:body></w:document>"#,
    );
    let odt = convert(&TestHost, &NullSink, &input, &input.with_extension("odt")).unwrap();
    let path = convert(&TestHost, &NullSink, &odt, &output).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "Title\x0c日本語\t\n  ✓");
    let target = input.with_extension("pdf");
    assert!(matches!(convert(&TestHost, &NullSink, &input, &target), Err(CodecError::Unsupported(_))));
    assert!(!target.exists());
}

#[test]
fn pdf_reflows_and_keeps_long_words() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("wide.txt");
    let sample = format!("{}\n{}", "word ".repeat(2000), "x".repeat(300));
    fs::write(&input, &sample).unwrap();
    let path = convert(&TestHost, &NullSink, &input, &input.with_extension("pdf")).unwrap();
    assert!(Document::load(&path).unwrap().get_pages().len() > 1);
    let copy = convert(&TestHost, &NullSink, &path, &input).unwrap();
    assert_eq!(fs::read_to_string(copy).unwrap().replace(['\n', '\x0c'], ""), sample.replace('\n', ""));
}

#[test]
fn standard_pdf_fonts_are_readable_and_pages_without_text_require_ocr() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.pdf");
    let mut doc = Document::with_version("1.4");
    let pages = doc.new_object_id();
    let font = doc.add_object(dictionary! {
        "Type"=>"Font", "Subtype"=>"Type1", "BaseFont"=>"Helvetica", "Encoding"=>"WinAnsiEncoding"
    });
    let body = doc.add_object(Stream::new(dictionary! {}, b"BT /F1 12 Tf 24 320 Td (A sample) Tj ET".to_vec()));
    let page = doc.add_object(dictionary! {
        "Type"=>"Page", "Parent"=>pages, "MediaBox"=>vec![0.into(),0.into(),400.into(),400.into()],
        "Contents"=>body, "Resources"=>dictionary! {"Font"=>dictionary! {"F1"=>font}},
    });
    doc.objects.insert(pages, dictionary! {"Type"=>"Pages", "Count"=>1, "Kids"=>vec![page.into()]}.into());
    let root = doc.add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages});
    doc.trailer.set("Root", root);
    doc.save(&input).unwrap();
    let docx = convert(&TestHost, &NullSink, &input, &input.with_extension("docx")).unwrap();
    let txt = convert(&TestHost, &NullSink, &docx, &input.with_extension("txt")).unwrap();
    assert_eq!(fs::read_to_string(txt).unwrap(), "A sample");
    doc.objects.insert(body, Stream::new(dictionary! {}, b"0 0 20 20 re f".to_vec()).into());
    doc.save(&input).unwrap();
    let result = input.with_extension("odt");
    assert!(
        matches!(convert(&TestHost,&NullSink,&input,&result), Err(CodecError::Unsupported(s)) if s.contains("OCR"))
    );
    assert!(!result.exists());
}

#[test]
fn conversion_only_txt_requires_extension_and_validates_the_whole_file() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::builtin();
    let bytes = b"words";
    assert_eq!(registry.sniff(bytes, "some.TXT").unwrap().plugin.id(), "txt");
    assert!(registry.sniff(bytes, "some.xyz").is_none());
    assert!(registry.sniff(b"data\0", "bad.txt").is_none());
    assert!(registry.sniff(&[255], "bad.txt").is_none());
    let mut data = vec![b'a'; SNIFF_LEN - 1];
    data.extend_from_slice("é".as_bytes());
    assert!(TXT.sniff(&data[..SNIFF_LEN]) > 0);
    data.resize(16 * 1024 - 1, b'a');
    data.extend_from_slice("📝".as_bytes());
    let input = InputSource::from_bytes("input.txt", data.clone(), dir.path());
    assert!(matches!(TXT.compress(&input, &ResolvedConfig::default(), &NullSink), Err(CodecError::AlreadyOptimal(_))));
    data.pop();
    let input = InputSource::from_bytes("input.txt", data, dir.path());
    assert!(matches!(TXT.compress(&input, &ResolvedConfig::default(), &NullSink), Err(CodecError::Unsupported(_))));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn excessive_expansion_and_malformed_packages_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("test.odt");
    let output = input.with_extension("txt");
    package(&input, "content.xml", r#"<text><p><s c="999999999"/></p></text>"#);
    assert!(matches!(convert(&TestHost, &NullSink, &input, &output), Err(CodecError::LimitExceeded(_))));
    package(&input, "content.xml", r#"<text><p>truncated"#);
    assert!(matches!(convert(&TestHost, &NullSink, &input, &output), Err(CodecError::Corrupt(_))));
    package(&input, "content.xml", "<!DOCTYPE text><text><p>unsupported</p></text>");
    assert!(matches!(convert(&TestHost, &NullSink, &input, &output), Err(CodecError::Corrupt(_))));
    assert!(!output.exists());
    fs::write(&output, "line\x0c".repeat(4096)).unwrap();
    assert!(matches!(convert(&TestHost, &NullSink, &output, &input), Err(CodecError::LimitExceeded(_))));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn invalid_encrypted_and_cancelled_documents_leave_no_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("file.txt");
    let output = input.with_extension("docx");
    for data in [b"\xff\xfd".as_slice(), b"binary\0data", b" \r\n\t"] {
        fs::write(&input, data).unwrap();
        assert!(matches!(convert(&TestHost, &NullSink, &input, &output), Err(CodecError::Unsupported(_))));
    }
    assert!(!supports("doc", "pdf"));
    fs::write(&input, SAMPLE).unwrap();
    struct Cancel(AtomicBool);
    impl ProgressSink for Cancel {
        fn progress(&self, percent: u8) {
            self.0.store(percent >= 95, Ordering::Relaxed);
        }
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }
    assert!(matches!(convert(&TestHost, &Cancel(AtomicBool::new(false)), &input, &output), Err(CodecError::Cancelled)));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    let Some(qpdf) = qpdf_exe() else {
        return;
    };
    let plain = convert(&TestHost, &NullSink, &input, &input.with_extension("pdf")).unwrap();
    let perm_only = dir.path().join("perm.pdf");
    let status =
        Command::new(&qpdf).args(["--encrypt", "", "owner", "256", "--"]).arg(&plain).arg(&perm_only).status().unwrap();
    assert!(status.success());
    let perm_out = dir.path().join("perm.docx");
    assert!(convert(&TestHost, &NullSink, &perm_only, &perm_out).is_ok());
    assert!(perm_out.exists());

    let locked = dir.path().join("protected.pdf");
    let status = Command::new(qpdf)
        .args(["--encrypt", "user-secret", "owner", "256", "--"])
        .arg(&plain)
        .arg(&locked)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(matches!(convert(&TestHost, &NullSink, &locked, &output), Err(CodecError::Unsupported(_))));
    assert!(!output.exists());
}
