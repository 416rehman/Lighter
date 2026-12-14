//! Document metadata: what standards the file claims, whether it is signed, and removal of
//! personal and editor data under `Strip`.

use lopdf::{Dictionary, Document, Object};

use super::analyze::decode_stream;
use super::filters::resolve;
use crate::sniff::memfind;

/// Conformance claims that constrain what may be removed or how the file is written.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Standards {
    /// PDF/A part (1, 2, 3, 4).
    pub pdfa_part: Option<u8>,
    /// PDF/A, PDF/X, PDF/UA, PDF/E or PDF/VT: the XMP packet is required.
    pub keep_xmp: bool,
    /// PDF/X keeps its identification in the document information dictionary.
    pub keep_info: bool,
}

pub(crate) fn catalog(doc: &Document) -> Option<&Dictionary> {
    resolve(doc, doc.trailer.get(b"Root").ok()?).as_dict().ok()
}

fn info(doc: &Document) -> Option<&Dictionary> {
    resolve(doc, doc.trailer.get(b"Info").ok()?).as_dict().ok()
}

pub(crate) fn standards(doc: &Document) -> Standards {
    let mut out = Standards::default();
    let xmp = catalog(doc)
        .and_then(|c| c.get(b"Metadata").ok())
        .and_then(|m| resolve(doc, m).as_stream().ok())
        .and_then(|s| decode_stream(doc, s));
    if let Some(xmp) = &xmp {
        out.pdfa_part = xmp_value(xmp, b"pdfaid:part").and_then(|v| v.trim().parse().ok());
        out.keep_xmp = [b"pdfaid:".as_slice(), b"pdfxid:", b"pdfuaid:", b"pdfe:", b"pdfvtid:"]
            .iter()
            .any(|ns| memfind(xmp, ns).is_some());
    }
    let pdfx = info(doc).is_some_and(|i| i.has(b"GTS_PDFXVersion"));
    out.keep_info = pdfx;
    out.keep_xmp |= pdfx;
    out
}

/// A property written either as an attribute (`ns:name="v"`) or an element (`<ns:name>v<`).
fn xmp_value(xmp: &[u8], name: &[u8]) -> Option<String> {
    let at = memfind(xmp, name)?;
    let rest = &xmp[at + name.len()..];
    let rest = rest.strip_prefix(b"=").map(|r| r.trim_ascii_start()).or_else(|| rest.strip_prefix(b">"))?;
    let (rest, end) = match rest.first() {
        Some(b'"') => (&rest[1..], b'"'),
        Some(b'\'') => (&rest[1..], b'\''),
        _ => (rest, b'<'),
    };
    let len = rest.iter().position(|&c| c == end)?;
    String::from_utf8(rest[..len].to_vec()).ok()
}

/// True when the document contains a digital signature or usage-rights `/Perms` dictionary.
pub(crate) fn is_signed(doc: &Document) -> bool {
    if catalog(doc).is_some_and(|c| c.has(b"Perms")) {
        return true;
    }
    doc.objects.values().any(|o| {
        let d = match o {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => return false,
        };
        d.has(b"ByteRange") && d.has(b"Contents") && (d.has(b"Filter") || d.has(b"SubFilter"))
    })
}

/// Removes usage-rights `/Perms` lock entries from the catalog dictionary.
pub(crate) fn strip_signature_locks(doc: &mut Document) {
    let Some(root) = doc.trailer.get(b"Root").ok().and_then(|o| o.as_reference().ok()) else {
        return;
    };
    if let Ok(cat) = doc.get_object_mut(root).and_then(|o| o.as_dict_mut()) {
        cat.remove(b"Perms");
    }
}

/// Removes the information dictionary, XMP packets, page-piece (editor) data and thumbnails.
/// `keep_piece_info` protects Illustrator files, whose editable artwork lives there.
pub(crate) fn strip(doc: &mut Document, standards: &Standards, keep_piece_info: bool) -> usize {
    let mut removed = 0;
    if !standards.keep_info && doc.trailer.has(b"Info") {
        let show_title = catalog(doc)
            .and_then(|c| c.get(b"ViewerPreferences").ok())
            .and_then(|v| resolve(doc, v).as_dict().ok())
            .and_then(|v| v.get(b"DisplayDocTitle").ok())
            .and_then(|v| v.as_bool().ok())
            .unwrap_or(false);
        let title = info(doc).and_then(|i| i.get(b"Title").ok()).map(|t| resolve(doc, t).clone());
        match (show_title, title) {
            // The viewer shows this title in its window: it is part of the document's face.
            (true, Some(title)) => {
                let mut kept = Dictionary::new();
                kept.set("Title", title);
                let id = doc.add_object(kept);
                doc.trailer.set("Info", id);
            }
            _ => {
                doc.trailer.remove(b"Info");
            }
        }
        removed += 1;
    }
    let root = doc.trailer.get(b"Root").and_then(Object::as_reference).ok();
    for (id, o) in doc.objects.iter_mut() {
        let d = match o {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &mut s.dict,
            _ => continue,
        };
        let is_catalog = Some(*id) == root;
        if d.has(b"Metadata") && !(is_catalog && standards.keep_xmp) {
            d.remove(b"Metadata");
            removed += 1;
        }
        if !keep_piece_info && d.remove(b"PieceInfo").is_some() {
            removed += 1;
        }
        if d.has_type(b"Page") && d.remove(b"Thumb").is_some() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{Stream, dictionary};

    fn doc(xmp: &str) -> Document {
        let mut doc = Document::with_version("1.7");
        let meta = doc
            .add_object(Stream::new(dictionary! { "Type" => "Metadata", "Subtype" => "XML" }, xmp.as_bytes().to_vec()));
        let thumb = doc.add_object(Stream::new(dictionary! {}, vec![0; 10]));
        let page = doc.add_object(dictionary! { "Type" => "Page", "Thumb" => thumb, "PieceInfo" => dictionary! {} });
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Metadata" => meta, "Pages" => page });
        let info = doc.add_object(
            dictionary! { "Author" => Object::string_literal("Ann"), "Title" => Object::string_literal("T") },
        );
        doc.trailer.set("Root", catalog);
        doc.trailer.set("Info", info);
        doc
    }

    #[test]
    fn strips_personal_and_editor_data() {
        let mut d = doc("<x:xmpmeta><dc:creator>Ann</dc:creator></x:xmpmeta>");
        let s = standards(&d);
        assert_eq!(s, Standards::default());
        assert!(strip(&mut d, &s, false) >= 4);
        assert!(!d.trailer.has(b"Info"));
        let c = catalog(&d).unwrap();
        assert!(!c.has(b"Metadata"));
        let page = resolve(&d, c.get(b"Pages").unwrap()).as_dict().unwrap();
        assert!(!page.has(b"Thumb") && !page.has(b"PieceInfo"));
    }

    #[test]
    fn pdfa_keeps_xmp_and_reports_part() {
        let mut d = doc(r#"<rdf:Description pdfaid:part="2" pdfaid:conformance="B"/>"#);
        let s = standards(&d);
        assert_eq!(s.pdfa_part, Some(2));
        assert!(s.keep_xmp);
        strip(&mut d, &s, true);
        assert!(catalog(&d).unwrap().has(b"Metadata"));
        assert_eq!(xmp_value(b"<pdfaid:part>1</pdfaid:part>", b"pdfaid:part").as_deref(), Some("1"));
    }

    #[test]
    fn display_doc_title_keeps_only_the_title() {
        let mut d = doc("");
        let root = d.trailer.get(b"Root").unwrap().as_reference().unwrap();
        d.get_object_mut(root)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("ViewerPreferences", dictionary! { "DisplayDocTitle" => true });
        strip(&mut d, &Standards::default(), false);
        let i = info(&d).unwrap();
        assert!(i.has(b"Title") && !i.has(b"Author"));
    }

    #[test]
    fn signatures_are_detected() {
        let mut d = doc("");
        assert!(!is_signed(&d));
        d.add_object(dictionary! { "Type" => "Sig", "Filter" => "Adobe.PPKLite", "ByteRange" => vec![0.into(), 10.into(), 20.into(), 30.into()], "Contents" => Object::string_literal("x") });
        assert!(is_signed(&d));
    }
}
