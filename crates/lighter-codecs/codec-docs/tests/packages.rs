//! End-to-end tests for DOCX, PPTX, ODT and EPUB packages built here with the `zip` crate and
//! read back with it: media resampled by display size, metadata stripped, relationships intact,
//! archive layout rules kept, and hostile archives rejected.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read, Write};

use common::run;
use lighter_plugin_sdk::common::{METADATA, reserved};
use lighter_plugin_sdk::{CodecPlugin, ParamValue, ResolvedConfig};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

fn build(entries: &[(&str, Vec<u8>, bool)]) -> Vec<u8> {
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data, deflate) in entries {
        let method = if *deflate { CompressionMethod::Deflated } else { CompressionMethod::Stored };
        w.start_file(*name, SimpleFileOptions::default().compression_method(method)).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// Name → (bytes, stored?) in archive order.
fn read_all(zip: &[u8]) -> Vec<(String, Vec<u8>, bool)> {
    let mut a = ZipArchive::new(Cursor::new(zip)).expect("output is a valid ZIP");
    (0..a.len())
        .map(|i| {
            let mut f = a.by_index(i).unwrap();
            let name = f.name().unwrap().to_string();
            let stored = f.compression() == CompressionMethod::Stored;
            let mut data = Vec::new();
            f.read_to_end(&mut data).unwrap();
            (name, data, stored)
        })
        .collect()
}

fn map(zip: &[u8]) -> BTreeMap<String, Vec<u8>> {
    read_all(zip).into_iter().map(|(n, d, _)| (n, d)).collect()
}

fn dims(data: &[u8]) -> (u32, u32) {
    if data.starts_with(b"\x89PNG") {
        let r = png::Decoder::new(Cursor::new(data)).read_info().unwrap();
        return (r.info().width, r.info().height);
    }
    let mut d = zune_jpeg::JpegDecoder::new(zune_jpeg::zune_core::bytestream::ZCursor::new(data));
    d.decode_headers().unwrap();
    let i = d.info().unwrap();
    (u32::from(i.width), u32::from(i.height))
}

fn text(data: &[u8]) -> &str {
    std::str::from_utf8(data).unwrap()
}

/// Every internal relationship target exists.
fn assert_rels_resolve(files: &BTreeMap<String, Vec<u8>>) {
    for (name, data) in files.iter().filter(|(n, _)| n.ends_with(".rels")) {
        let (dir, file) = name.rsplit_once('/').unwrap();
        let base = dir.strip_suffix("_rels").unwrap().trim_end_matches('/');
        let _ = file;
        for target in text(data).split("Target=\"").skip(1).map(|t| t.split('"').next().unwrap()) {
            if target.contains("://") {
                continue;
            }
            let resolved = if let Some(abs) = target.strip_prefix('/') {
                abs.to_owned()
            } else {
                let mut parts: Vec<&str> = base.split('/').filter(|p| !p.is_empty()).collect();
                for seg in target.split('/') {
                    match seg {
                        ".." => {
                            parts.pop();
                        }
                        "." | "" => {}
                        s => parts.push(s),
                    }
                }
                parts.join("/")
            };
            assert!(files.contains_key(&resolved), "{name}: {target} -> {resolved} missing");
        }
    }
}

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

fn docx() -> Vec<u8> {
    let photo = common::encode_png(1600, 1200, 3, &common::photo(1600, 1200, 3));
    let jpeg = common::encode_jpeg(1200, 900, 3, &common::photo(1200, 900, 3), 92);
    let thumb = common::encode_jpeg(64, 48, 3, &common::photo(64, 48, 3), 80);
    let drawing = |rid: &str, cx: u64, cy: u64| {
        format!(
            r#"<w:r><w:drawing><wp:inline><wp:extent cx="{cx}" cy="{cy}"/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic><pic:blipFill><a:blip r:embed="{rid}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>"#
        )
    };
    let body = format!(
        r#"<w:p w:rsidR="00A1B2C3" w:rsidRDefault="00A1B2C3"><w:r w:rsidRPr="00D4E5F6"><w:t>Quarterly numbers</w:t></w:r></w:p><w:p>{}</w:p><w:p>{}</w:p>{}"#,
        drawing("rId5", 1_828_800, 1_371_600),
        drawing("rId6", 914_400, 685_800),
        "<w:p><w:r><w:t>Filler text that repeats and repeats.</w:t></w:r></w:p>".repeat(300)
    );
    let document = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="{W}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><w:body>{body}<w:sectPr><w:pgSz w:w="11906" w:h="16838"/></w:sectPr></w:body></w:document>"#
    );
    build(&[
        ("[Content_Types].xml", br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Default Extension="jpeg" ContentType="image/jpeg"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/settings.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.settings+xml"/><Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/><Override PartName="/docProps/app.xml" ContentType="application/vnd.openxmlformats-officedocument.extended-properties+xml"/></Types>"#.to_vec(), true),
        ("_rels/.rels", br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties" Target="docProps/app.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/><Relationship Id="rId4" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/thumbnail" Target="docProps/thumbnail.jpeg"/><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#.to_vec(), true),
        ("docProps/core.xml", br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Quarterly</dc:title><dc:creator>Ann Example</dc:creator><cp:lastModifiedBy>Bo Example</cp:lastModifiedBy></cp:coreProperties>"#.to_vec(), true),
        ("docProps/app.xml", br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties"><Pages>3</Pages><Company>Example Corp</Company></Properties>"#.to_vec(), true),
        ("docProps/thumbnail.jpeg", thumb, false),
        ("word/document.xml", document.into_bytes(), true),
        ("word/settings.xml", format!(r#"<w:settings xmlns:w="{W}"><w:zoom w:percent="100"/><w:rsids><w:rsidRoot w:val="00A1B2C3"/><w:rsid w:val="00A1B2C3"/><w:rsid w:val="00D4E5F6"/></w:rsids></w:settings>"#).into_bytes(), true),
        ("word/_rels/document.xml.rels", br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/settings" Target="settings.xml"/><Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/><Relationship Id="rId6" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image2.jpeg"/><Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/" TargetMode="External"/></Relationships>"#.to_vec(), true),
        ("word/media/image1.png", photo, false),
        ("word/media/image2.jpeg", jpeg, false),
    ])
}

#[test]
fn docx_media_metadata_and_relationships() {
    let input = docx();
    let (result, sink) =
        run(&codec_docs::DOCX, "report.docx", input.clone(), &common::with_previews(ResolvedConfig::new()));
    let meta = result.unwrap();
    assert_eq!(meta.extension, "docx");
    let out = common::bytes(&meta);
    assert!(out.len() * 3 < input.len(), "{} -> {}", input.len(), out.len());
    let files = map(&out);
    assert_eq!(dims(&files["word/media/image1.png"]), (300, 225), "1600 px over 2 in resampled to 150 dpi");
    assert_eq!(dims(&files["word/media/image2.jpeg"]), (150, 113));
    assert!(!files.contains_key("docProps/thumbnail.jpeg"));
    assert!(!text(&files["_rels/.rels"]).contains("thumbnail"));
    let core = text(&files["docProps/core.xml"]);
    assert!(core.contains("Quarterly") && !core.contains("Ann Example") && !core.contains("Bo Example"));
    assert!(!text(&files["docProps/app.xml"]).contains("Example Corp"));
    let document = text(&files["word/document.xml"]);
    assert!(!document.contains("w:rsid") && document.contains("Quarterly numbers"));
    assert!(!text(&files["word/settings.xml"]).contains("w:rsids"));
    assert_rels_resolve(&files);

    let order: Vec<String> = read_all(&out).into_iter().map(|(n, ..)| n).collect();
    let original: Vec<String> =
        read_all(&input).into_iter().map(|(n, ..)| n).filter(|n| n != "docProps/thumbnail.jpeg").collect();
    assert_eq!(order, original, "entry order preserved");
    assert_eq!(sink.pages.lock().unwrap().first().map(|p| p.2), Some(3));
}

/// `jpeg` tagged with EXIF orientation `o`.
fn with_orientation(jpeg: &[u8], o: u16) -> Vec<u8> {
    let mut exif = b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec();
    exif.extend_from_slice(&o.to_be_bytes());
    exif.extend_from_slice(&[0; 6]);
    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&u16::try_from(exif.len() + 2).unwrap().to_be_bytes());
    out.extend_from_slice(&exif);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// A DOCX showing each `(media name, data, width in, height in)` picture once.
fn docx_with(pictures: &[(&str, Vec<u8>, f64, f64)]) -> Vec<u8> {
    let mut runs = String::new();
    let mut rels = String::new();
    for (n, (name, _, w, h)) in pictures.iter().enumerate() {
        let (cx, cy) = ((w * 914_400.0) as u64, (h * 914_400.0) as u64);
        runs.push_str(&format!(
            r#"<w:p><w:r><w:drawing><wp:inline><wp:extent cx="{cx}" cy="{cy}"/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic><pic:blipFill><a:blip r:embed="rId{n}"/></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>"#
        ));
        rels.push_str(&format!(
            r#"<Relationship Id="rId{n}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/{name}"/>"#
        ));
    }
    let document = format!(
        r#"<w:document xmlns:w="{W}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><w:body>{runs}</w:body></w:document>"#
    );
    let mut entries = vec![
        ("[Content_Types].xml", br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="jpeg" ContentType="image/jpeg"/><Default Extension="gif" ContentType="image/gif"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.to_vec(), true),
        ("_rels/.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#.to_vec(), true),
        ("word/document.xml", document.into_bytes(), true),
        ("word/_rels/document.xml.rels", format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{rels}</Relationships>"#).into_bytes(), true),
    ];
    let names: Vec<String> = pictures.iter().map(|(name, ..)| format!("word/media/{name}")).collect();
    for ((_, data, ..), name) in pictures.iter().zip(&names) {
        entries.push((name.as_str(), data.clone(), false));
    }
    build(&entries)
}

#[test]
fn pictures_fit_their_displayed_size_with_the_documents_threads() {
    // Stored 1200×900 and turned upright by its tag (6): shown 900×1200 in a 1.5×2 in frame.
    let turned = with_orientation(&common::encode_jpeg(1200, 900, 3, &common::photo(1200, 900, 3), 92), 6);
    // Any raster format the images codec reads gets a bound; this GIF is only its header.
    let gif = [b"GIF89a".as_slice(), &[0x40, 0x06, 0xB0, 0x04, 0, 0, 0], &[0x3B]].concat();
    let input = docx_with(&[("turned.jpeg", turned, 1.5, 2.0), ("banner.gif", gif, 4.0, 3.0)]);
    let config = ResolvedConfig::new().with(reserved::THREADS, ParamValue::Number(3.0));
    let (result, _) = run(&codec_docs::DOCX, "fit.docx", input, &config);
    let files = map(&common::bytes(&result.unwrap()));

    let turned = common::requests("turned.jpeg");
    assert_eq!(turned.len(), 1);
    let request = &turned[0];
    assert_eq!(request.max_dimensions, Some((225, 300)), "150 dpi of the displayed 1.5×2 in");
    assert!(request.preserve_orientation_tag);
    assert_eq!((request.target_format.as_deref(), request.threads), (None, 3));
    assert_eq!(dims(&files["word/media/turned.jpeg"]), (300, 225), "stored order kept");

    let banner = common::requests("banner.gif");
    assert_eq!(banner.len(), 1);
    assert_eq!(banner[0].max_dimensions, Some((600, 450)), "1600×1200 GIF shown 4×3 in");
}

#[test]
fn docx_keep_metadata_and_lossless_keep_everything_semantic() {
    let config = ResolvedConfig::new().with(METADATA.key, ParamValue::Enum(1)).with("intensity", ParamValue::Enum(0));
    let input = docx();
    let (result, _) = run(&codec_docs::DOCX, "report.docx", input.clone(), &config);
    let out = common::bytes(&result.unwrap());
    let before = map(&input);
    let after = map(&out);
    assert_eq!(before.keys().collect::<Vec<_>>(), after.keys().collect::<Vec<_>>());
    for (name, data) in &before {
        if !name.starts_with("word/media/") {
            assert_eq!(&after[name], data, "{name} changed");
        }
    }
    assert_eq!(dims(&after["word/media/image1.png"]), (1600, 1200));
}

#[test]
fn pptx_slide_size_and_grouped_pictures() {
    let photo = common::encode_jpeg(2000, 1500, 3, &common::photo(2000, 1500, 3), 90);
    let slide = r#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:cSld><p:spTree><p:grpSp><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="1371600"/><a:chOff x="0" y="0"/><a:chExt cx="3657600" cy="2743200"/></a:xfrm></p:grpSpPr><p:pic><p:blipFill><a:blip r:embed="rId2"/></p:blipFill><p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="3657600" cy="2743200"/></a:xfrm></p:spPr></p:pic></p:grpSp></p:spTree></p:cSld></p:sld>"#;
    let input = build(&[
        ("[Content_Types].xml", br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="jpeg" ContentType="image/jpeg"/><Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/><Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/></Types>"#.to_vec(), true),
        ("_rels/.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/></Relationships>"#.to_vec(), true),
        ("ppt/presentation.xml", br#"<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst><p:sldSz cx="12192000" cy="6858000"/></p:presentation>"#.to_vec(), true),
        ("ppt/_rels/presentation.xml.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/></Relationships>"#.to_vec(), true),
        ("ppt/slides/slide1.xml", slide.as_bytes().to_vec(), true),
        ("ppt/slides/_rels/slide1.xml.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.jpeg"/></Relationships>"#.to_vec(), true),
        ("ppt/media/image1.jpeg", photo, false),
    ]);
    let (result, sink) =
        run(&codec_docs::PPTX, "deck.pptx", input.clone(), &common::with_previews(ResolvedConfig::new()));
    let out = common::bytes(&result.unwrap());
    let files = map(&out);
    // Drawn 4x3 in inside a group scaled by one half: 2000 px over 2 in → 300 px at 150 dpi.
    assert_eq!(dims(&files["ppt/media/image1.jpeg"]), (300, 225));
    assert_rels_resolve(&files);
    let pages = sink.pages.lock().unwrap();
    assert_eq!(pages.as_slice(), [(960.0, 540.0, 1)]);
}

fn odt() -> Vec<u8> {
    let picture = common::encode_png(1200, 900, 3, &common::photo(1200, 900, 3));
    let manifest = br#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/><manifest:file-entry manifest:full-path="meta.xml" manifest:media-type="text/xml"/><manifest:file-entry manifest:full-path="styles.xml" manifest:media-type="text/xml"/><manifest:file-entry manifest:full-path="Thumbnails/thumbnail.png" manifest:media-type="image/png"/><manifest:file-entry manifest:full-path="Pictures/photo.png" manifest:media-type="image/png"/></manifest:manifest>"#;
    let content = format!(
        r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:xlink="http://www.w3.org/1999/xlink"><office:body><office:text><text:p><draw:frame draw:name="Image1" svg:width="2in" svg:height="1.5in"><draw:image xlink:href="Pictures/photo.png"/></draw:frame></text:p>{}</office:text></office:body></office:document-content>"#,
        "<text:p>Some repeated paragraph text.</text:p>".repeat(200)
    );
    build(&[
        ("mimetype", b"application/vnd.oasis.opendocument.text".to_vec(), false),
        ("content.xml", content.into_bytes(), true),
        ("styles.xml", br#"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0"><office:automatic-styles><style:page-layout style:name="pm1"><style:page-layout-properties fo:page-width="21.001cm" fo:page-height="29.7cm"/></style:page-layout></office:automatic-styles></office:document-styles>"#.to_vec(), true),
        ("meta.xml", br#"<office:document-meta xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:meta="urn:oasis:names:tc:opendocument:xmlns:meta:1.0" xmlns:dc="http://purl.org/dc/elements/1.1/"><office:meta><meta:initial-creator>Ann Example</meta:initial-creator><dc:creator>Bo Example</dc:creator><dc:title>Kept title</dc:title><meta:document-statistic meta:page-count="2"/></office:meta></office:document-meta>"#.to_vec(), true),
        ("Thumbnails/thumbnail.png", common::encode_png(32, 32, 3, &common::photo(32, 32, 3)), false),
        ("Pictures/photo.png", picture, false),
        ("META-INF/manifest.xml", manifest.to_vec(), true),
    ])
}

#[test]
fn odt_layout_thumbnail_and_frames() {
    let input = odt();
    let (result, sink) =
        run(&codec_docs::ODT, "notes.odt", input.clone(), &common::with_previews(ResolvedConfig::new()));
    let out = common::bytes(&result.unwrap());
    assert!(out.len() < input.len());
    let entries = read_all(&out);
    assert_eq!(entries[0].0, "mimetype");
    assert!(entries[0].2, "mimetype stays stored");
    assert_eq!(&out[30..38], b"mimetype");
    assert_eq!(&out[38..38 + 39], b"application/vnd.oasis.opendocument.text");
    let files = map(&out);
    assert!(!files.contains_key("Thumbnails/thumbnail.png"));
    assert!(!text(&files["META-INF/manifest.xml"]).contains("Thumbnails"));
    let meta = text(&files["meta.xml"]);
    assert!(!meta.contains("Ann Example") && !meta.contains("Bo Example") && meta.contains("Kept title"));
    assert_eq!(dims(&files["Pictures/photo.png"]), (300, 225));
    let pages = sink.pages.lock().unwrap();
    let (w, h, n) = pages[0];
    assert!((w - 595.3).abs() < 0.5 && (h - 841.9).abs() < 0.5 && n == 2, "{w} {h} {n}");
}

#[test]
fn epub_keeps_mimetype_first_and_recompresses_images() {
    let cover = common::encode_jpeg(800, 1200, 3, &common::photo(800, 1200, 3), 95);
    let input = build(&[
        ("mimetype", b"application/epub+zip".to_vec(), false),
        ("META-INF/container.xml", br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(), true),
        ("OEBPS/content.opf", br#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id"><metadata/><manifest><item id="c1" href="chapter1.xhtml" media-type="application/xhtml+xml"/><item id="cover" href="images/cover.jpg" media-type="image/jpeg"/></manifest><spine><itemref idref="c1"/></spine></package>"#.to_vec(), true),
        ("OEBPS/chapter1.xhtml", format!("<html><body>{}</body></html>", "<p>Chapter text goes on.</p>".repeat(500)).into_bytes(), false),
        ("OEBPS/images/cover.jpg", cover.clone(), false),
        ("iTunesMetadata.plist", b"<plist><dict><key>purchaser</key><string>ann@example.com</string></dict></plist>".to_vec(), true),
    ]);
    let (result, sink) = run(&codec_docs::EPUB, "book.epub", input.clone(), &ResolvedConfig::new());
    assert!(sink.pages.lock().unwrap().is_empty(), "headless runs send no preview");
    let out = common::bytes(&result.unwrap());
    let entries = read_all(&out);
    assert_eq!((entries[0].0.as_str(), entries[0].2), ("mimetype", true));
    let files = map(&out);
    assert!(files["OEBPS/images/cover.jpg"].len() < cover.len());
    assert_eq!(dims(&files["OEBPS/images/cover.jpg"]), (800, 1200), "EPUB pages reflow: no resampling");
    assert!(!files.contains_key("iTunesMetadata.plist"));
    assert!(out.len() < input.len());
}

#[test]
fn hostile_archives_are_rejected() {
    let ct = br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#.to_vec();
    let bomb =
        build(&[("[Content_Types].xml", ct.clone(), true), ("word/document.xml", vec![b' '; 100_000_000], true)]);
    assert!(bomb.len() < 1_000_000);
    let (r, _) = run(&codec_docs::DOCX, "bomb.docx", bomb, &ResolvedConfig::new());
    assert_eq!(r.unwrap_err().kind(), "LimitExceeded");

    let traversal = build(&[("[Content_Types].xml", ct.clone(), true), ("../../evil.dll", b"MZ".to_vec(), false)]);
    let (r, _) = run(&codec_docs::DOCX, "t.docx", traversal, &ResolvedConfig::new());
    assert_eq!(r.unwrap_err().kind(), "Corrupt");

    let mut dup = build(&[
        ("[Content_Types].xml", ct.clone(), true),
        ("word/a.xml", b"1".to_vec(), false),
        ("word/b.xml", b"2".to_vec(), false),
    ]);
    let positions: Vec<usize> =
        dup.windows(10).enumerate().filter(|(_, w)| *w == b"word/b.xml").map(|(i, _)| i).collect();
    for p in positions {
        dup[p + 5] = b'a';
    }
    let (r, _) = run(&codec_docs::DOCX, "d.docx", dup, &ResolvedConfig::new());
    assert_eq!(r.unwrap_err().kind(), "Corrupt");

    for data in [
        Vec::new(),
        b"PK\x03\x04".to_vec(),
        docx()[..5000].to_vec(),
        b"PK\x05\x06".iter().chain([0u8; 18].iter()).copied().collect(),
    ] {
        let (r, _) = run(&codec_docs::DOCX, "x.docx", data, &ResolvedConfig::new());
        assert!(r.is_err());
    }
}

#[test]
fn target_size_and_sniffing() {
    let input = docx();
    let (result, _) = run(&codec_docs::DOCX, "report.docx", input.clone(), &common::with_target(1_000));
    assert!(result.unwrap().notes.iter().any(|n| n == "target not reachable"));

    let header = &input[..input.len().min(4096)];
    let scores: Vec<(&str, u8)> =
        [&codec_docs::DOCX, &codec_docs::PPTX, &codec_docs::XLSX, &codec_docs::ODT, &codec_docs::EPUB]
            .iter()
            .map(|c| (c.id(), c.sniff(header)))
            .collect();
    let best = scores.iter().max_by_key(|(_, s)| *s).unwrap();
    assert_eq!(best.0, "docx", "{scores:?}");
    assert!(best.1 >= 200);
    let odt_header = odt();
    assert!(codec_docs::ODT.sniff(&odt_header[..4096.min(odt_header.len())]) >= 240);
    assert_eq!(codec_docs::ODS.sniff(&odt_header[..4096.min(odt_header.len())]), 0);
    let ids: HashSet<&str> = scores.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids.len(), 5);
}
