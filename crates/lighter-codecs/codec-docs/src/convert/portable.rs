use std::collections::BTreeMap;
use std::fmt::Write;

use lighter_plugin_sdk::{CodecError, ProgressSink};
use lopdf::{Document, LoadOptions, Object, ObjectId, Stream, dictionary};
use subsetter::GlyphRemapper;
use ttf_parser::Face;

use super::{MAX_PAGES, MAX_TEXT, PAGE, page_limit, text_limit};
use crate::util::{Stage, check_cancel};

const FONT: &[u8] = include_bytes!("../../../../../assets/fonts/Inter-Variable.ttf");
const FONT_NAME: &str = "LIGHTR+Inter-Regular";
const STREAM_LIMIT: usize = 32 << 20;

pub(super) fn read(bytes: &[u8], sink: &dyn ProgressSink) -> Result<String, CodecError> {
    let options = LoadOptions { max_decompressed_size: Some(STREAM_LIMIT), ..Default::default() };
    let doc = Document::load_mem_with_options(bytes, options)
        .map_err(|e| CodecError::Corrupt(format!("Cannot read this PDF ({e})")))?;
    if doc.is_encrypted() || doc.was_encrypted() || doc.trailer.has(b"Encrypt") {
        return Err(CodecError::Unsupported("Unlock the PDF before converting it".into()));
    }
    let pages = doc.page_iter().take(MAX_PAGES + 1).count();
    if pages > MAX_PAGES {
        return Err(page_limit());
    }
    let mut text = String::new();
    let stage = Stage::new(sink, 6, 46);
    for number in 1..=pages {
        check_cancel(sink)?;
        let extracted = doc
            .extract_text_with_limit(&[number as u32], STREAM_LIMIT)
            .map_err(|e| CodecError::Corrupt(format!("Cannot read PDF text on page {number} ({e})")))?;
        let page = extracted.trim_end_matches('\n');
        if number > 1 {
            text.push(PAGE);
        }
        if text.len() + page.len() > MAX_TEXT {
            return Err(text_limit());
        }
        text.push_str(page);
        stage.report(number as u64, pages as u64);
    }
    Ok(text)
}

struct Glyph {
    cid: u16,
    width: i64,
}

// Give each Unicode character a separate CID even when several characters
// share a glyph. Both the visible text and its copyable Unicode value survive.
fn embed_font(
    doc: &mut Document,
    text: &str,
    sink: &dyn ProgressSink,
) -> Result<(ObjectId, BTreeMap<char, Glyph>), CodecError> {
    let face = Face::parse(FONT, 0).map_err(|_| CodecError::Corrupt("Cannot read the bundled PDF font".into()))?;
    let scale = |n: i64| n * 1000 / i64::from(face.units_per_em());
    let mut glyphs = BTreeMap::new();
    let mut mapper = GlyphRemapper::new();
    let mut gids = vec![0, 0]; // CID 0 is .notdef
    let mut widths = Vec::new();
    for (i, c) in text.chars().enumerate() {
        if i % 32768 == 0 {
            check_cancel(sink)?;
        }
        if matches!(c, '\n' | PAGE) {
            continue;
        }
        let c = if c == '\t' { ' ' } else { c };
        if glyphs.contains_key(&c) {
            continue;
        }
        let gid = face.glyph_index(c).ok_or_else(|| {
            CodecError::Unsupported(format!(
                "The PDF font cannot display U+{:04X}. Use DOCX or ODT to keep this text.",
                c as u32
            ))
        })?;
        let cid = u16::try_from(glyphs.len() + 1).map_err(|_| text_limit())?;
        let width = scale(i64::from(face.glyph_hor_advance(gid).unwrap_or(face.units_per_em())));
        gids.extend_from_slice(&mapper.remap(gid.0).to_be_bytes());
        widths.push(Object::Integer(width));
        glyphs.insert(c, Glyph { cid, width });
    }
    let bytes = subsetter::subset(FONT, 0, &mapper)
        .map_err(|e| CodecError::Corrupt(format!("Cannot embed the PDF font ({e})")))?;
    let file = doc.add_object(Stream::new(dictionary! {"Length1" => bytes.len() as i64}, bytes));
    let bbox = face.global_bounding_box();
    let bounds: Vec<Object> = [bbox.x_min, bbox.y_min, bbox.x_max, bbox.y_max]
        .into_iter()
        .map(|n| Object::Integer(scale(i64::from(n))))
        .collect();
    let descriptor = doc.add_object(dictionary! {
        "Type" => "FontDescriptor", "FontName" => FONT_NAME, "Flags" => 32,
        "FontBBox" => bounds, "ItalicAngle" => 0, "StemV" => 80,
        "Ascent" => scale(i64::from(face.ascender())), "Descent" => scale(i64::from(face.descender())),
        "CapHeight" => scale(i64::from(face.capital_height().unwrap_or(face.ascender()))), "FontFile2" => file,
    });
    let gid_map = doc.add_object(Stream::new(dictionary! {}, gids));
    let descendant = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => FONT_NAME,
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"), "Ordering" => Object::string_literal("Identity"), "Supplement" => 0,
        },
        "FontDescriptor" => descriptor, "CIDToGIDMap" => gid_map, "W" => vec![1.into(), Object::Array(widths)],
    });
    let unicode = doc.add_object(Stream::new(dictionary! {}, unicode_map(&glyphs)));
    let font = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => FONT_NAME, "Encoding" => "Identity-H",
        "DescendantFonts" => vec![descendant.into()], "ToUnicode" => unicode,
    });
    Ok((font, glyphs))
}

fn unicode_map(glyphs: &BTreeMap<char, Glyph>) -> Vec<u8> {
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
",
    );
    for (index, (c, glyph)) in glyphs.iter().enumerate() {
        if index % 100 == 0 {
            writeln!(cmap, "{} beginbfchar", (glyphs.len() - index).min(100)).unwrap();
        }
        write!(cmap, "<{:04X}> <", glyph.cid).unwrap();
        for unit in c.encode_utf16(&mut [0; 2]) {
            write!(cmap, "{unit:04X}").unwrap();
        }
        cmap.push_str(">\n");
        if index % 100 == 99 || index + 1 == glyphs.len() {
            cmap.push_str("endbfchar\n");
        }
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    cmap.into_bytes()
}

// Letter paper with 54 pt margins and 11 pt type. Prefer breaking at spaces,
// falling back to a glyph boundary for a long URL or a word wider than a page.
fn wrap<'a>(line: &'a str, glyphs: &BTreeMap<char, Glyph>) -> (&'a str, &'a str) {
    let mut width = 0;
    let mut last_break = None;
    for (index, c) in line.char_indices() {
        width += if c == '\t' { 4 * glyphs[&' '].width } else { glyphs[&c].width };
        if width > (612 - 108) * 1000 / 11 && index > 0 {
            return line.split_at(last_break.unwrap_or(index));
        }
        if c == ' ' || c == '\t' {
            last_break = Some(index + 1);
        }
    }
    (line, "")
}

pub(super) fn write(text: &str, sink: &dyn ProgressSink) -> Result<Vec<u8>, CodecError> {
    let mut doc = Document::with_version("1.7");
    let (font, glyphs) = embed_font(&mut doc, text, sink)?;
    let pages = doc.new_object_id();
    let mut kids = Vec::<Object>::new();
    let stage = Stage::new(sink, 58, 90);
    let mut done = 0;
    for section in text.split(PAGE) {
        let mut lines = section.split('\n').peekable();
        let mut rest = "";
        while !rest.is_empty() || lines.peek().is_some() {
            check_cancel(sink)?;
            if kids.len() == MAX_PAGES {
                return Err(page_limit());
            }
            let mut stream = String::from("BT\n/F1 11 Tf\n15 TL\n54 730 Td\n");
            for _ in 0..46 {
                if rest.is_empty() {
                    let Some(line) = lines.next() else { break };
                    rest = line;
                }
                let (line, tail) = wrap(rest, &glyphs);
                rest = tail;
                stream.push('<');
                for c in line.chars() {
                    let (c, count) = if c == '\t' { (' ', 4) } else { (c, 1) };
                    for _ in 0..count {
                        write!(stream, "{:04X}", glyphs[&c].cid).unwrap();
                    }
                }
                stream.push_str("> Tj\nT*\n");
                done += line.len() + usize::from(tail.is_empty());
            }
            stream.push_str("ET\n");
            let content = doc.add_object(Stream::new(dictionary! {}, stream.into_bytes()));
            kids.push(
                doc.add_object(dictionary! {
                    "Type" => "Page", "Parent" => pages, "MediaBox" => vec![0.into(),0.into(),612.into(),792.into()],
                    "Contents" => content, "Resources" => dictionary! {"Font" => dictionary! { "F1" => font }},
                })
                .into(),
            );
            stage.report(done as u64, text.len() as u64);
        }
    }
    doc.objects.insert(pages, dictionary! { "Type"=>"Pages", "Count"=>kids.len() as i64, "Kids"=>kids }.into());
    let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", root);
    check_cancel(sink)?;
    doc.compress();
    let mut encoded = Vec::new();
    doc.save_to(&mut encoded)?;
    Ok(encoded)
}
