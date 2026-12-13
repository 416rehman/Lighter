//! Subsetting of fully embedded TrueType fonts used through `Type0`/`CIDFontType2` with an
//! Identity encoding: the program keeps only the glyphs the document shows, a `CIDToGIDMap`
//! maps the unchanged CIDs (so `/W` and `/ToUnicode` stay valid) to the new glyph ids, and the
//! names get a subset tag as the PDF specification requires.

use std::collections::{BTreeSet, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use super::analyze::Analysis;
use super::filters::{self, resolve};
use crate::limits::MAX_FONT_BYTES;
use crate::util::fnv1a64;

/// Where the pieces of one candidate font live.
#[derive(Debug, Clone)]
struct Parts {
    type0: ObjectId,
    /// `None` when the descendant dictionary is inline in the `Type0` font.
    descendant: Option<ObjectId>,
    descriptor: ObjectId,
    program: ObjectId,
}

fn is_tagged(name: &[u8]) -> bool {
    name.len() > 7 && name[6] == b'+' && name[..6].iter().all(u8::is_ascii_uppercase)
}

fn descendant<'a>(doc: &'a Document, type0: &'a Dictionary) -> Option<(Option<ObjectId>, &'a Dictionary)> {
    let Object::Array(d) = resolve(doc, type0.get(b"DescendantFonts").ok()?) else { return None };
    match d.first()? {
        Object::Reference(id) => Some((Some(*id), doc.objects.get(id)?.as_dict().ok()?)),
        Object::Dictionary(dict) => Some((None, dict)),
        _ => None,
    }
}

fn parts(doc: &Document, id: ObjectId) -> Option<Parts> {
    let type0 = doc.objects.get(&id)?.as_dict().ok()?;
    if type0.get(b"Subtype").and_then(Object::as_name).ok()? != b"Type0" {
        return None;
    }
    let encoding = resolve(doc, type0.get(b"Encoding").ok()?).as_name().ok()?;
    if encoding != b"Identity-H" && encoding != b"Identity-V" {
        return None;
    }
    let (descendant_id, cid) = descendant(doc, type0)?;
    if cid.get(b"Subtype").and_then(Object::as_name).ok()? != b"CIDFontType2" {
        return None;
    }
    let base = resolve(doc, cid.get(b"BaseFont").ok()?).as_name().ok()?;
    if is_tagged(base) {
        return None;
    }
    let descriptor = cid.get(b"FontDescriptor").ok()?.as_reference().ok()?;
    let program = doc.objects.get(&descriptor)?.as_dict().ok()?.get(b"FontFile2").ok()?.as_reference().ok()?;
    doc.objects.get(&program)?.as_stream().ok()?;
    match cid.get(b"CIDToGIDMap").map(|m| resolve(doc, m)) {
        Err(_) | Ok(Object::Name(_)) | Ok(Object::Stream(_)) => {}
        Ok(_) => return None,
    }
    Some(Parts { type0: id, descendant: descendant_id, descriptor, program })
}

/// Fonts whose glyph usage the analysis should collect.
pub(crate) fn candidates(doc: &Document) -> HashSet<ObjectId> {
    doc.objects.iter().filter_map(|(id, _)| parts(doc, *id).map(|_| *id)).collect()
}

/// Summary of the font stage.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Report {
    pub subset: usize,
    pub bytes_saved: usize,
}

/// Subsets every candidate whose glyph usage is completely known.
pub(crate) fn subset_all(doc: &mut Document, analysis: &Analysis, cancel: &dyn Fn() -> bool) -> Report {
    let mut report = Report::default();
    let mut ids: Vec<ObjectId> = candidates(doc).into_iter().collect();
    ids.sort_unstable();
    for id in ids {
        if cancel() {
            break;
        }
        let Some(p) = parts(doc, id) else { continue };
        if !analysis.font_complete(id) || shared(analysis, &p) {
            continue;
        }
        let codes = analysis.font_codes.get(&id).cloned().unwrap_or_default();
        match subset_one(doc, &p, &codes) {
            Some(saved) => {
                report.subset += 1;
                report.bytes_saved += saved;
            }
            None => tracing::debug!(font = ?id, "font left whole"),
        }
    }
    report
}

/// A program, descriptor or descendant used by more than one font would lose glyphs the
/// other font needs.
fn shared(analysis: &Analysis, p: &Parts) -> bool {
    let count = |id: ObjectId| analysis.referrers.get(&id).map_or(0, Vec::len);
    count(p.program) != 1 || count(p.descriptor) != 1 || p.descendant.is_some_and(|d| count(d) != 1)
}

fn subset_one(doc: &mut Document, p: &Parts, codes: &BTreeSet<u16>) -> Option<usize> {
    let program = doc.objects.get(&p.program)?.as_stream().ok()?;
    let chain = filters::chain(doc, &program.dict)?;
    let data = filters::decode_all(&program.content, &chain, MAX_FONT_BYTES).ok()?;
    let face = ttf_parser::Face::parse(&data, 0).ok()?;
    face.tables().glyf?;
    let glyph_count = face.number_of_glyphs();

    let type0 = doc.objects.get(&p.type0)?.as_dict().ok()?;
    let (_, cid) = descendant(doc, type0)?;
    let cid_to_gid: Option<Vec<u8>> = match cid.get(b"CIDToGIDMap").map(|m| resolve(doc, m)) {
        Ok(Object::Stream(s)) => {
            let chain = filters::chain(doc, &s.dict)?;
            Some(filters::decode_all(&s.content, &chain, 1 << 20).ok()?)
        }
        _ => None,
    };
    let gid_of = |cid: u16| -> u16 {
        match &cid_to_gid {
            None => cid,
            Some(map) => {
                map.get(usize::from(cid) * 2..usize::from(cid) * 2 + 2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]))
            }
        }
    };
    let used: Vec<(u16, u16)> = codes.iter().map(|&c| (c, gid_of(c))).filter(|&(_, g)| g < glyph_count).collect();
    let gids: BTreeSet<u16> = used.iter().map(|&(_, g)| g).collect();

    let mut remapper = subsetter::GlyphRemapper::new();
    for &g in &gids {
        remapper.remap(g);
    }
    // The subsetter must not take the process down on a malformed font.
    let sub = catch_unwind(AssertUnwindSafe(|| subsetter::subset(&data, 0, &remapper))).ok()?.ok()?;
    let new_face = ttf_parser::Face::parse(&sub, 0).ok()?;
    if new_face.number_of_glyphs() < remapper.num_gids() {
        return None;
    }
    for &g in &gids {
        let n = remapper.get(g)?;
        let (old, new) = (ttf_parser::GlyphId(g), ttf_parser::GlyphId(n));
        if face.glyph_bounding_box(old) != new_face.glyph_bounding_box(new)
            || face.glyph_hor_advance(old) != new_face.glyph_hor_advance(new)
        {
            return None;
        }
    }

    let max_cid = used.iter().map(|&(c, _)| c).max().unwrap_or(0);
    let mut map = vec![0u8; (usize::from(max_cid) + 1) * 2];
    for &(c, g) in &used {
        let n = remapper.get(g)?;
        map[usize::from(c) * 2..usize::from(c) * 2 + 2].copy_from_slice(&n.to_be_bytes());
    }
    // The map is mostly zeros and deflates to almost nothing; the font must shrink for real.
    if sub.len() + map.len() / 16 >= data.len() {
        return None;
    }

    let base = resolve(doc, cid.get(b"BaseFont").ok()?).as_name().ok()?.to_vec();
    let mut seed = Vec::with_capacity(gids.len() * 2 + base.len());
    gids.iter().for_each(|g| seed.extend_from_slice(&g.to_be_bytes()));
    seed.extend_from_slice(&base);
    let tag = subset_tag(fnv1a64(&seed, 0x5eed));
    let tagged = |name: &[u8]| [tag.as_slice(), b"+", name].concat();

    let has_cidset = doc.objects.get(&p.descriptor)?.as_dict().ok()?.has(b"CIDSet");
    let map_id = doc.add_object(Stream::new(Dictionary::new(), map));
    let cidset_id = has_cidset.then(|| {
        let mut bits = vec![0u8; usize::from(max_cid) / 8 + 1];
        for c in std::iter::once(0).chain(used.iter().map(|&(c, _)| c)) {
            bits[usize::from(c) / 8] |= 0x80 >> (c % 8);
        }
        doc.add_object(Stream::new(Dictionary::new(), bits))
    });

    let saved = data.len() - sub.len();
    let sub_len = sub.len() as i64;
    let Some(Object::Stream(program)) = doc.objects.get_mut(&p.program) else { return None };
    program.dict.remove(b"Filter");
    program.dict.remove(b"DecodeParms");
    program.dict.set("Length1", sub_len);
    program.set_content(sub);

    let descriptor = doc.objects.get_mut(&p.descriptor)?.as_dict_mut().ok()?;
    descriptor.set("FontName", Object::Name(tagged(&base)));
    if let Some(id) = cidset_id {
        descriptor.set("CIDSet", id);
    }
    let update_cid = |d: &mut Dictionary| {
        d.set("BaseFont", Object::Name(tagged(&base)));
        d.set("CIDToGIDMap", map_id);
    };
    match p.descendant {
        Some(id) => update_cid(doc.objects.get_mut(&id)?.as_dict_mut().ok()?),
        None => {
            let type0 = doc.objects.get_mut(&p.type0)?.as_dict_mut().ok()?;
            let Ok(Object::Array(d)) = type0.get_mut(b"DescendantFonts") else { return None };
            update_cid(d.first_mut()?.as_dict_mut().ok()?);
        }
    }
    let type0 = doc.objects.get_mut(&p.type0)?.as_dict_mut().ok()?;
    if let Ok(Object::Name(name)) = type0.get(b"BaseFont")
        && !is_tagged(name)
    {
        let renamed = tagged(name);
        type0.set("BaseFont", Object::Name(renamed));
    }
    Some(saved)
}

/// Six uppercase letters derived from the subset (ISO 32000-1 §9.6.4).
fn subset_tag(mut h: u64) -> [u8; 6] {
    let mut tag = [b'A'; 6];
    for c in &mut tag {
        *c = b'A' + (h % 26) as u8;
        h /= 26;
    }
    tag
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use lopdf::dictionary;

    /// A TrueType font with `n` square glyphs of different sizes (glyph 0 is .notdef).
    pub(crate) fn truetype(n: u16) -> Vec<u8> {
        fn be16(v: &mut Vec<u8>, x: u16) {
            v.extend_from_slice(&x.to_be_bytes());
        }
        fn be32(v: &mut Vec<u8>, x: u32) {
            v.extend_from_slice(&x.to_be_bytes());
        }
        let mut glyf = Vec::new();
        let mut loca = Vec::new();
        for g in 0..n {
            be32(&mut loca, glyf.len() as u32);
            let size = 100 + g as i16 * 7;
            // One contour, four on-curve points, explicit 16-bit coordinates.
            for v in [1i16, 0, 0, size, size] {
                glyf.extend_from_slice(&v.to_be_bytes());
            }
            be16(&mut glyf, 3);
            be16(&mut glyf, 0);
            glyf.extend_from_slice(&[1, 1, 1, 1]);
            for x in [0i16, size, 0, -size] {
                glyf.extend_from_slice(&x.to_be_bytes());
            }
            for y in [0i16, 0, size, 0] {
                glyf.extend_from_slice(&y.to_be_bytes());
            }
            // Padding: real fonts carry hinting bytecode; make glyphs a realistic size.
            glyf.extend(std::iter::repeat_n(0u8, 200));
            while glyf.len() % 4 != 0 {
                glyf.push(0);
            }
        }
        be32(&mut loca, glyf.len() as u32);
        let mut head = Vec::new();
        be32(&mut head, 0x0001_0000);
        be32(&mut head, 0x0001_0000);
        be32(&mut head, 0);
        be32(&mut head, 0x5F0F_3CF5);
        be16(&mut head, 0);
        be16(&mut head, 1000);
        head.extend_from_slice(&[0; 16]);
        for v in [0i16, 0, 1000, 1000] {
            head.extend_from_slice(&v.to_be_bytes());
        }
        be16(&mut head, 0);
        be16(&mut head, 8);
        be16(&mut head, 2);
        be16(&mut head, 1);
        be16(&mut head, 0);
        let mut hhea = Vec::new();
        be32(&mut hhea, 0x0001_0000);
        for v in [800i16, -200, 0] {
            hhea.extend_from_slice(&v.to_be_bytes());
        }
        be16(&mut hhea, 1000);
        hhea.extend_from_slice(&[0; 22]);
        be16(&mut hhea, n);
        let mut maxp = Vec::new();
        be32(&mut maxp, 0x0001_0000);
        be16(&mut maxp, n);
        maxp.extend_from_slice(&[0; 26]);
        let mut hmtx = Vec::new();
        for g in 0..n {
            be16(&mut hmtx, 500 + g);
            be16(&mut hmtx, 0);
        }
        let mut post = Vec::new();
        be32(&mut post, 0x0003_0000);
        post.extend_from_slice(&[0; 28]);
        let tables: [(&[u8; 4], Vec<u8>); 7] = [
            (b"glyf", glyf),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", hmtx),
            (b"loca", loca),
            (b"maxp", maxp),
            (b"post", post),
        ];
        let mut font = Vec::new();
        be32(&mut font, 0x0001_0000);
        be16(&mut font, tables.len() as u16);
        font.extend_from_slice(&[0, 0x40, 0, 2, 0, 0x30]);
        let mut offset = 12 + 16 * tables.len();
        let mut body = Vec::new();
        for (tag, data) in &tables {
            font.extend_from_slice(*tag);
            be32(&mut font, 0);
            be32(&mut font, offset as u32);
            be32(&mut font, data.len() as u32);
            body.extend_from_slice(data);
            while body.len() % 4 != 0 {
                body.push(0);
            }
            offset = 12 + 16 * tables.len() + body.len();
        }
        font.extend_from_slice(&body);
        font
    }

    /// A document with one Type0 font over [`truetype`]; returns (doc, font id, program id).
    pub(crate) fn font_doc(n: u16) -> (Document, ObjectId, ObjectId) {
        let mut doc = Document::with_version("1.7");
        let program = doc.add_object(Stream::new(dictionary! {}, truetype(n)));
        let descriptor = doc.add_object(
            dictionary! { "Type" => "FontDescriptor", "FontName" => "Squares", "FontFile2" => program, "Flags" => 4 },
        );
        let cid = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => "Squares",
            "CIDSystemInfo" => dictionary! { "Registry" => Object::string_literal("Adobe"), "Ordering" => Object::string_literal("Identity"), "Supplement" => 0 },
            "FontDescriptor" => descriptor, "CIDToGIDMap" => "Identity",
        });
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "Squares", "Encoding" => "Identity-H",
            "DescendantFonts" => vec![cid.into()],
        });
        (doc, font, program)
    }

    #[test]
    fn generated_font_parses() {
        let font = truetype(40);
        let face = ttf_parser::Face::parse(&font, 0).unwrap();
        assert_eq!(face.number_of_glyphs(), 40);
        assert!(face.glyph_bounding_box(ttf_parser::GlyphId(5)).is_some());
    }

    #[test]
    fn subsets_and_maps_cids() {
        let (mut doc, font, program) = font_doc(60);
        assert!(candidates(&doc).contains(&font));
        let before = doc.objects[&program].as_stream().unwrap().content.len();
        let codes: BTreeSet<u16> = [3, 17, 42].into_iter().collect();
        let p = parts(&doc, font).unwrap();
        let saved = subset_one(&mut doc, &p, &codes).unwrap();
        let after = doc.objects[&program].as_stream().unwrap();
        assert_eq!(before - after.content.len(), saved);
        let face = ttf_parser::Face::parse(&after.content, 0).unwrap();
        assert_eq!(face.number_of_glyphs(), 4);
        let type0 = doc.objects[&font].as_dict().unwrap();
        let base = type0.get(b"BaseFont").unwrap().as_name().unwrap();
        assert!(is_tagged(base), "{}", String::from_utf8_lossy(base));
        let (_, cid) = descendant(&doc, type0).unwrap();
        let map_id = cid.get(b"CIDToGIDMap").unwrap().as_reference().unwrap();
        let map = &doc.objects[&map_id].as_stream().unwrap().content;
        let gid = |c: usize| u16::from_be_bytes([map[c * 2], map[c * 2 + 1]]);
        assert_eq!((gid(3), gid(17), gid(42), gid(5)), (1, 2, 3, 0));
        // Glyph 17 kept its outline and advance under its new id.
        let original = truetype(60);
        let old = ttf_parser::Face::parse(&original, 0).unwrap();
        assert_eq!(old.glyph_bounding_box(ttf_parser::GlyphId(17)), face.glyph_bounding_box(ttf_parser::GlyphId(2)));
        assert_eq!(old.glyph_hor_advance(ttf_parser::GlyphId(17)), face.glyph_hor_advance(ttf_parser::GlyphId(2)));
        assert!(parts(&doc, font).is_none(), "tagged fonts are not subset twice");
    }

    #[test]
    fn malformed_programs_are_left_alone() {
        let (mut doc, font, program) = font_doc(10);
        doc.objects
            .get_mut(&program)
            .unwrap()
            .as_stream_mut()
            .unwrap()
            .set_content(b"\x00\x01\x00\x00garbage".to_vec());
        let p = parts(&doc, font).unwrap();
        assert!(subset_one(&mut doc, &p, &[1u16].into_iter().collect()).is_none());
        let mut truncated = truetype(30);
        truncated.truncate(truncated.len() / 2);
        doc.objects.get_mut(&program).unwrap().as_stream_mut().unwrap().set_content(truncated);
        assert!(subset_one(&mut doc, &p, &[1u16].into_iter().collect()).is_none());
    }
}
