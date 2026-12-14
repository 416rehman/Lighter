//! End-to-end PDF tests on documents built here with lopdf: high-resolution images placed small,
//! an embedded TrueType font, metadata, encryption, and hostile input. Tests marked "with qpdf"
//! also run the bundled qpdf from `LIGHTER_TOOLS_DIR` when it is set.

mod common;

use std::collections::BTreeSet;
use std::process::Command;

use common::{qpdf_exe, run, without_tools};
use lighter_plugin_sdk::common::{INTENSITY, METADATA};
use lighter_plugin_sdk::{CodecPlugin, ParamValue, ResolvedConfig};
use lopdf::{Document, Object, Stream, dictionary};

const PAGE_TEXT: &[u8] = b"BT /F1 24 Tf 72 400 Td <0003001100110005> Tj ET\n";

/// A one-page PDF: a 1600x1200 JPEG drawn 2x1.5 in, a 1200x900 Flate photo drawn 1x0.75 in,
/// text in a 300-glyph embedded TrueType font, plus Info, XMP, a thumbnail and PieceInfo.
fn sample(extra_pages: usize) -> Vec<u8> {
    let mut doc = Document::with_version("1.4");
    let dct = doc.add_object(Stream::new(
        dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 1600, "Height" => 1200, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "DCTDecode" },
        common::encode_jpeg(1600, 1200, 3, &common::photo(1600, 1200, 3), 92),
    ));
    let raw = common::photo(1200, 900, 3);
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    std::io::Write::write_all(&mut z, &raw).unwrap();
    let flate = doc.add_object(Stream::new(
        dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 1200, "Height" => 900, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "FlateDecode" },
        z.finish().unwrap(),
    ));
    let program = doc.add_object(Stream::new(dictionary! {}, common::truetype(300)));
    let descriptor = doc.add_object(dictionary! { "Type" => "FontDescriptor", "FontName" => "Squares", "FontFile2" => program, "Flags" => 4, "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()], "ItalicAngle" => 0, "Ascent" => 800, "Descent" => -200, "CapHeight" => 700, "StemV" => 80 });
    let cid = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => "Squares",
        "CIDSystemInfo" => dictionary! { "Registry" => Object::string_literal("Adobe"), "Ordering" => Object::string_literal("Identity"), "Supplement" => 0 },
        "FontDescriptor" => descriptor, "CIDToGIDMap" => "Identity", "DW" => 500,
    });
    let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "Squares", "Encoding" => "Identity-H", "DescendantFonts" => vec![cid.into()] });
    let mut content = b"q 144 0 0 108 72 600 cm /Im1 Do Q q 72 0 0 54 300 600 cm /Im2 Do Q\n".to_vec();
    content.extend_from_slice(PAGE_TEXT);
    let content = doc.add_object(Stream::new(dictionary! {}, content));
    let thumb = doc.add_object(Stream::new(dictionary! { "Width" => 2, "Height" => 2 }, vec![0; 12]));
    let pages = doc.new_object_id();
    let resources = dictionary! { "XObject" => dictionary! { "Im1" => dct, "Im2" => flate }, "Font" => dictionary! { "F1" => font } };
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages, "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content, "Resources" => resources.clone(), "Thumb" => thumb, "PieceInfo" => dictionary! { "App" => dictionary! { "Private" => Object::string_literal("editor state") } },
    });
    let mut kids = vec![Object::Reference(page)];
    for i in 0..extra_pages {
        let c = doc.add_object(Stream::new(
            dictionary! {},
            format!("BT /F1 12 Tf 72 700 Td <0004> Tj ET % page {i}\n").into_bytes(),
        ));
        kids.push(Object::Reference(doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages, "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()], "Contents" => c, "Resources" => resources.clone() })));
    }
    let count = kids.len() as i64;
    doc.objects.insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count }));
    let xmp = doc.add_object(Stream::new(
        dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
        b"<x:xmpmeta xmlns:x='adobe:ns:meta/'><dc:creator>Ann Example</dc:creator></x:xmpmeta>".to_vec(),
    ));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages, "Metadata" => xmp });
    let info = doc.add_object(dictionary! { "Author" => Object::string_literal("Ann Example"), "Creator" => Object::string_literal("Test"), "Title" => Object::string_literal("Report") });
    doc.trailer.set("Root", catalog);
    doc.trailer.set("Info", info);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn load(bytes: &[u8]) -> Document {
    Document::load_mem(bytes).unwrap_or_else(|e| panic!("output does not parse: {e}"))
}

fn image_dims(doc: &Document) -> BTreeSet<(i64, i64)> {
    doc.objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .filter(|s| s.dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|n| n == b"Image"))
        .map(|s| (s.dict.get(b"Width").unwrap().as_i64().unwrap(), s.dict.get(b"Height").unwrap().as_i64().unwrap()))
        .collect()
}

fn qpdf_check(bytes: &[u8]) {
    let Some(qpdf) = qpdf_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.pdf");
    std::fs::write(&path, bytes).unwrap();
    let out = Command::new(qpdf).arg("--check").arg(&path).output().unwrap();
    assert!(matches!(out.status.code(), Some(0)), "qpdf --check failed:\n{}", String::from_utf8_lossy(&out.stdout));
}

fn strip_balanced() -> ResolvedConfig {
    ResolvedConfig::new()
}

#[test]
fn optimises_images_fonts_and_metadata() {
    let input = sample(0);
    let (result, sink) = run(&codec_docs::PDF, "report.pdf", input.clone(), &common::with_previews(strip_balanced()));
    let meta = result.unwrap();
    let out = common::bytes(&meta);
    assert_eq!(meta.extension, "pdf");
    assert!(out.len() * 4 < input.len(), "{} -> {}", input.len(), out.len());
    qpdf_check(&out);

    let doc = load(&out);
    assert_eq!(doc.get_pages().len(), 1);
    assert_eq!(image_dims(&doc), [(150, 113), (300, 225)].into_iter().collect());
    assert!(doc.trailer.get(b"Info").is_err(), "Info removed");
    let catalog = doc.catalog().unwrap();
    assert!(!catalog.has(b"Metadata"), "XMP removed");
    let page_id = *doc.get_pages().values().next().unwrap();
    let page = doc.get_object(page_id).unwrap().as_dict().unwrap();
    assert!(!page.has(b"Thumb") && !page.has(b"PieceInfo"));
    assert!(doc.get_page_content(page_id).windows(PAGE_TEXT.len()).any(|w| w == PAGE_TEXT), "text survives");

    let type0 = doc
        .objects
        .values()
        .filter_map(|o| o.as_dict().ok())
        .find(|d| d.get(b"Subtype").and_then(Object::as_name).is_ok_and(|n| n == b"Type0"))
        .unwrap();
    let base = type0.get(b"BaseFont").unwrap().as_name().unwrap();
    assert_eq!(base[6], b'+', "subset tag on {}", String::from_utf8_lossy(base));
    let program = doc.objects.values().filter_map(|o| o.as_stream().ok()).find(|s| s.dict.has(b"Length1")).unwrap();
    let font = program.decompressed_content().unwrap_or_else(|_| program.content.clone());
    let face = ttf_parser::Face::parse(&font, 0).unwrap();
    assert_eq!(face.number_of_glyphs(), 4, "notdef + CIDs 3, 5, 17");

    let pages = sink.pages.lock().unwrap();
    assert_eq!(pages.as_slice(), [(612.0, 792.0, 1)]);
    assert_eq!(sink.progress.lock().unwrap().last(), Some(&100));
}

#[test]
fn keep_metadata_and_lossless() {
    let config = ResolvedConfig::new().with(METADATA.key, ParamValue::Enum(1)).with(INTENSITY.key, ParamValue::Enum(0));
    let input = sample(0);
    let (result, _) = run(&codec_docs::PDF, "report.pdf", input.clone(), &config);
    let out = common::bytes(&result.unwrap());
    assert!(out.len() < input.len());
    qpdf_check(&out);
    let doc = load(&out);
    assert!(doc.trailer.get(b"Info").is_ok());
    assert!(doc.catalog().unwrap().has(b"Metadata"));
    assert_eq!(image_dims(&doc), [(1200, 900), (1600, 1200)].into_iter().collect(), "Lossless never resamples");
    let flate = doc
        .objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .find(|s| s.dict.get(b"Width").and_then(Object::as_i64).ok() == Some(1200))
        .unwrap();
    assert_eq!(flate.decompressed_content().unwrap(), common::photo(1200, 900, 3), "pixels unchanged");
}

#[test]
fn works_without_qpdf() {
    let input = sample(3);
    let (result, sink) = without_tools(|| run(&codec_docs::PDF, "report.pdf", input.clone(), &strip_balanced()));
    assert!(sink.pages.lock().unwrap().is_empty(), "headless runs send no preview");
    let out = common::bytes(&result.unwrap());
    assert!(out.len() < input.len());
    assert_eq!(load(&out).get_pages().len(), 4);
    qpdf_check(&out);
}

#[test]
fn brotli_streams_need_pdf_2() {
    let config = ResolvedConfig::new().with(codec_docs::STREAMS.key, ParamValue::Enum(1));
    let (result, _) = run(&codec_docs::PDF, "report.pdf", sample(2), &config);
    let out = common::bytes(&result.unwrap());
    assert!(out.starts_with(b"%PDF-2.0"));
    let doc = Document::load_mem(&out).unwrap();
    let brotli = doc
        .objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .any(|s| s.dict.get(b"Filter").and_then(Object::as_name).is_ok_and(|n| n == b"BrotliDecode"));
    assert!(brotli);
}

#[test]
fn target_size_lowers_quality_or_reports() {
    let input = sample(0);
    let (first, _) = run(&codec_docs::PDF, "report.pdf", input.clone(), &strip_balanced());
    let normal = common::bytes(&first.unwrap()).len() as u64;
    let (result, _) = run(&codec_docs::PDF, "report.pdf", input.clone(), &common::with_target(normal * 2 / 3));
    let meta = result.unwrap();
    let out = common::bytes(&meta);
    assert!((out.len() as u64) < normal, "retries made it smaller: {} vs {normal}", out.len());
    let (result, _) = run(&codec_docs::PDF, "report.pdf", input, &common::with_target(100));
    assert!(result.unwrap().notes.iter().any(|n| n == "target not reachable"));
}

#[test]
fn encrypted_pdf_stays_encrypted_with_qpdf() {
    let Some(qpdf) = qpdf_exe() else {
        eprintln!("LIGHTER_TOOLS_DIR not set; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.pdf");
    std::fs::write(&plain, sample(0)).unwrap();
    let encrypt = |user: &str, name: &str| {
        let out = dir.path().join(name);
        let status = Command::new(&qpdf)
            .args(["--encrypt", user, "owner-secret", "256", "--"])
            .arg(&plain)
            .arg(&out)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::read(out).unwrap()
    };
    let permissions_only = encrypt("", "perm.pdf");
    let (result, _) = run(&codec_docs::PDF, "perm.pdf", permissions_only.clone(), &strip_balanced());
    let out = common::bytes(&result.unwrap());
    assert!(out.len() < permissions_only.len());
    let path = dir.path().join("out.pdf");
    std::fs::write(&path, &out).unwrap();
    let is_encrypted = Command::new(&qpdf).arg("--is-encrypted").arg(&path).status().unwrap();
    assert_eq!(is_encrypted.code(), Some(0), "encryption re-applied");
    let check = Command::new(&qpdf).arg("--check").arg(&path).output().unwrap();
    assert_eq!(check.status.code(), Some(0), "{}", String::from_utf8_lossy(&check.stdout));

    let locked = encrypt("user-secret", "locked.pdf");
    let (result, _) = run(&codec_docs::PDF, "locked.pdf", locked, &strip_balanced());
    assert_eq!(result.unwrap_err().kind(), "Unsupported");
}

#[test]
fn encrypted_pdf_without_qpdf_is_refused() {
    let Some(qpdf) = qpdf_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.pdf");
    let enc = dir.path().join("enc.pdf");
    std::fs::write(&plain, sample(0)).unwrap();
    let status = Command::new(&qpdf).args(["--encrypt", "", "o", "256", "--"]).arg(&plain).arg(&enc).status().unwrap();
    assert!(status.success());
    let data = std::fs::read(&enc).unwrap();
    let (result, _) = without_tools(|| run(&codec_docs::PDF, "enc.pdf", data, &strip_balanced()));
    assert_eq!(result.unwrap_err().kind(), "EngineUnavailable");
}

#[test]
fn signed_pdf_is_optimized() {
    let mut doc = Document::load_mem(&sample(0)).unwrap();
    let sig = doc.add_object(dictionary! { "Type" => "Sig", "Filter" => "Adobe.PPKLite", "SubFilter" => "adbe.pkcs7.detached", "ByteRange" => vec![0.into(), 100.into(), 200.into(), 300.into()], "Contents" => Object::String(vec![0; 64], lopdf::StringFormat::Hexadecimal) });
    let field = doc.add_object(dictionary! { "FT" => "Sig", "T" => Object::string_literal("Signature1"), "V" => sig });
    let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
    doc.get_object_mut(root)
        .unwrap()
        .as_dict_mut()
        .unwrap()
        .set("AcroForm", dictionary! { "Fields" => vec![field.into()], "SigFlags" => 3 });
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    let (result, _) = run(&codec_docs::PDF, "signed.pdf", bytes, &strip_balanced());
    let meta = result.expect("signed PDF should optimize without restriction");
    assert!(meta.notes.iter().any(|n| n.contains("Digital signature removed")), "{:?}", meta.notes);
}

#[test]
fn hostile_input_fails_cleanly() {
    let cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"%PDF-1.7\n".to_vec(),
        b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF".to_vec(),
        b"%PDF-1.4\n1 0 obj << /Length 99999999999 >> stream\nxx\nendstream endobj".to_vec(),
        {
            let s = sample(0);
            s[..s.len() / 2].to_vec()
        },
        {
            let mut s = sample(0);
            let n = s.len();
            for i in (200..n).step_by(97) {
                s[i] ^= 0x5A;
            }
            s
        },
    ];
    for (i, data) in cases.into_iter().enumerate() {
        for tools in [true, false] {
            let go = || run(&codec_docs::PDF, "x.pdf", data.clone(), &strip_balanced()).0;
            let result = if tools { go() } else { without_tools(go) };
            if let Ok(meta) = result {
                // Whatever is produced must itself be a readable PDF.
                Document::load_mem(&common::bytes(&meta))
                    .unwrap_or_else(|e| panic!("case {i}: unreadable output: {e}"));
            }
        }
    }
}

#[test]
fn sniffing() {
    assert!(codec_docs::PDF.sniff(b"%PDF-1.7\n%\xE2\xE3") >= 200);
    let mut junk = vec![b' '; 500];
    junk.extend_from_slice(b"%PDF-1.4");
    assert!(codec_docs::PDF.sniff(&junk) >= 200);
    assert_eq!(codec_docs::PDF.sniff(b"PK\x03\x04"), 0);
}

#[test]
fn password_pdf_without_qpdf_is_refused() {
    let Some(qpdf) = qpdf_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.pdf");
    let enc = dir.path().join("enc.pdf");
    std::fs::write(&plain, sample(0)).unwrap();
    let status =
        Command::new(&qpdf).args(["--encrypt", "user", "o", "256", "--"]).arg(&plain).arg(&enc).status().unwrap();
    assert!(status.success());
    let data = std::fs::read(&enc).unwrap();
    let (result, _) = without_tools(|| run(&codec_docs::PDF, "enc.pdf", data, &strip_balanced()));
    assert_eq!(result.unwrap_err().kind(), "EngineUnavailable");
}
