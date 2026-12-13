//! Office Open XML packaging (OPC): relationships, content types, metadata stripping and
//! reference validation.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::sniff::memfind;
use crate::xml::{self, Element};

pub(crate) const CONTENT_TYPES: &str = "[Content_Types].xml";
const REL_THUMBNAIL: &str = "/metadata/thumbnail";
const REL_CORE: &str = "/metadata/core-properties";
const REL_APP: &str = "/extended-properties";
const W_NS: &[u8] = b"xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"";

/// One `<Relationship>`.
#[derive(Debug, Clone)]
pub(crate) struct Rel {
    pub id: String,
    pub rel_type: String,
    pub target: String,
    pub external: bool,
    pub span: Range<usize>,
}

pub(crate) fn parse_rels(xml: &[u8]) -> Result<Vec<Rel>, String> {
    Ok(xml::parse(xml)?
        .into_iter()
        .filter(|e| e.local() == "Relationship")
        .filter_map(|e| {
            Some(Rel {
                id: e.attr("Id")?.to_owned(),
                rel_type: e.attr("Type").unwrap_or_default().to_owned(),
                target: e.attr("Target")?.to_owned(),
                external: e.attr("TargetMode").is_some_and(|m| m.eq_ignore_ascii_case("External")),
                span: e.span.clone(),
            })
        })
        .collect())
}

/// The part a relationships part describes: `word/_rels/document.xml.rels` → `word/document.xml`,
/// `_rels/.rels` → `""` (the package).
pub(crate) fn source_of_rels(rels: &str) -> Option<String> {
    let (dir, file) = rels.rsplit_once('/').unwrap_or(("", rels));
    if !crate::util::ends_with_ignore_case(file, ".rels") {
        return None;
    }
    let source_file = &file[..file.len() - ".rels".len()];
    let parent = if dir.eq_ignore_ascii_case("_rels") {
        ""
    } else {
        let cut = dir.len().checked_sub("/_rels".len())?;
        if !dir.as_bytes()[cut..].eq_ignore_ascii_case(b"/_rels") {
            return None;
        }
        &dir[..cut]
    };
    Some(if parent.is_empty() { source_file.to_owned() } else { format!("{parent}/{source_file}") })
}

/// Resolves a relationship target against its source part, returning a package part name
/// without a leading slash. Percent-escapes are decoded as OPC part names require.
pub(crate) fn resolve_target(source_part: &str, target: &str) -> String {
    let target = target.split('#').next().unwrap_or(target);
    let decoded = percent_decode(target);
    let mut parts: Vec<&str> = if decoded.starts_with('/') {
        Vec::new()
    } else {
        match source_part.rfind('/') {
            Some(i) => source_part[..i].split('/').collect(),
            None => Vec::new(),
        }
    };
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// `[Content_Types].xml`.
#[derive(Debug, Default)]
pub(crate) struct ContentTypes {
    /// Lowercase extension → content type.
    pub defaults: HashMap<String, String>,
    /// Lowercase part name (no leading slash) → (content type, element span).
    pub overrides: HashMap<String, (String, Range<usize>)>,
}

impl ContentTypes {
    pub(crate) fn parse(xml: &[u8]) -> Result<Self, String> {
        let mut ct = ContentTypes::default();
        for e in xml::parse(xml)? {
            match e.local() {
                "Default" => {
                    if let (Some(ext), Some(t)) = (e.attr("Extension"), e.attr("ContentType")) {
                        ct.defaults.insert(ext.to_ascii_lowercase(), t.to_owned());
                    }
                }
                "Override" => {
                    if let (Some(p), Some(t)) = (e.attr("PartName"), e.attr("ContentType")) {
                        let name = percent_decode(p.trim_start_matches('/')).to_ascii_lowercase();
                        ct.overrides.insert(name, (t.to_owned(), e.span.clone()));
                    }
                }
                _ => {}
            }
        }
        Ok(ct)
    }

    pub(crate) fn content_type(&self, part: &str) -> Option<&str> {
        let lower = part.to_ascii_lowercase();
        if let Some((t, _)) = self.overrides.get(&lower) {
            return Some(t);
        }
        let ext = crate::util::part_extension(&lower);
        self.defaults.get(&ext).map(String::as_str)
    }
}

/// Edits that remove personal and editor data from an OOXML package.
#[derive(Debug, Default)]
pub(crate) struct StripPlan {
    /// Parts to delete (lowercase names).
    pub drop: HashSet<String>,
    /// Parts to replace: lowercase name → new content.
    pub replace: HashMap<String, Vec<u8>>,
}

/// Reads a part's bytes by name.
pub(crate) type PartReader<'r> = dyn Fn(&str) -> Option<Vec<u8>> + 'r;

/// Plans metadata removal: the thumbnail (part, relationship and content-type override), personal
/// fields of the core and extended properties, Word revision-session IDs, Excel's saved file path.
pub(crate) fn plan_strip(names: &[String], read: &PartReader<'_>) -> StripPlan {
    let mut plan = StripPlan::default();
    let Some(root_rels_xml) = read("_rels/.rels") else { return plan };
    let Ok(root_rels) = parse_rels(&root_rels_xml) else { return plan };

    let mut rels_removals = Vec::new();
    let mut thumbnails = Vec::new();
    let mut core = None;
    let mut app = None;
    for rel in root_rels.iter().filter(|r| !r.external) {
        let target = resolve_target("", &rel.target);
        if rel.rel_type.ends_with(REL_THUMBNAIL) {
            rels_removals.push(rel.span.clone());
            thumbnails.push(target.to_ascii_lowercase());
        } else if rel.rel_type.ends_with(REL_CORE) {
            core = Some(target);
        } else if rel.rel_type.ends_with(REL_APP) {
            app = Some(target);
        }
    }
    if !thumbnails.is_empty() {
        plan.replace.insert("_rels/.rels".into(), xml::remove_ranges(&root_rels_xml, rels_removals));
        if let Some(ct_xml) = read(CONTENT_TYPES)
            && let Ok(ct) = ContentTypes::parse(&ct_xml)
        {
            let spans: Vec<_> =
                thumbnails.iter().filter_map(|t| ct.overrides.get(t).map(|(_, span)| span.clone())).collect();
            if !spans.is_empty() {
                plan.replace.insert(CONTENT_TYPES.to_ascii_lowercase(), xml::remove_ranges(&ct_xml, spans));
            }
        }
        // A thumbnail that another relationship still uses stays (its relationship is gone).
        for t in thumbnails {
            if !referenced_elsewhere(names, read, &t) {
                plan.drop.insert(t);
            }
        }
    }
    if let Some(core) = core
        && let Some(edited) =
            read(&core).and_then(|x| remove_elements(&x, &["creator", "lastModifiedBy", "lastPrinted"]))
    {
        plan.replace.insert(core.to_ascii_lowercase(), edited);
    }
    if let Some(app) = app
        && let Some(edited) = read(&app).and_then(|x| remove_elements(&x, &["Company", "Manager"]))
    {
        plan.replace.insert(app.to_ascii_lowercase(), edited);
    }
    for name in names {
        let lower = name.to_ascii_lowercase();
        if plan.drop.contains(&lower) || plan.replace.contains_key(&lower) {
            continue;
        }
        if lower.starts_with("word/") && lower.ends_with(".xml") {
            if let Some(edited) = read(name).and_then(|x| strip_rsids(&x)) {
                plan.replace.insert(lower, edited);
            }
        } else if lower == "xl/workbook.xml"
            && let Some(edited) = read(name).and_then(|x| remove_abs_path(&x))
        {
            plan.replace.insert(lower, edited);
        }
    }
    plan
}

/// True when a relationship other than the package-level thumbnail points at `part`.
fn referenced_elsewhere(names: &[String], read: &PartReader<'_>, part: &str) -> bool {
    names.iter().filter(|n| n.to_ascii_lowercase().ends_with(".rels") && !n.eq_ignore_ascii_case("_rels/.rels")).any(
        |rels_name| {
            let Some(source) = source_of_rels(rels_name) else { return false };
            let Some(xml) = read(rels_name) else { return false };
            parse_rels(&xml).map_or(true, |rels| {
                rels.iter().any(|r| !r.external && resolve_target(&source, &r.target).eq_ignore_ascii_case(part))
            })
        },
    )
}

/// Removes every element with one of these local names. `None` when nothing matched or the part
/// does not parse.
pub(crate) fn remove_elements(xml_bytes: &[u8], locals: &[&str]) -> Option<Vec<u8>> {
    let elements = xml::parse(xml_bytes).ok()?;
    let spans: Vec<_> = elements.iter().filter(|e| locals.contains(&e.local())).map(|e| e.span.clone()).collect();
    (!spans.is_empty()).then(|| xml::remove_ranges(xml_bytes, spans))
}

/// Removes `w:rsid*` attributes and the `<w:rsids>` table. Revision-session IDs record editing
/// sessions only; they are random hex that compresses poorly.
pub(crate) fn strip_rsids(xml_bytes: &[u8]) -> Option<Vec<u8>> {
    memfind(xml_bytes, b"w:rsid")?;
    let head = &xml_bytes[..xml_bytes.len().min(16 << 10)];
    memfind(head, W_NS)?;
    let mut reader = Reader::from_reader(xml_bytes);
    reader.config_mut().trim_text(false);
    let mut out = Vec::with_capacity(xml_bytes.len());
    let mut copied = 0usize;
    let mut skip_depth: Option<usize> = None;
    let mut skip_start = 0usize;
    let mut depth = 0usize;
    loop {
        let before = reader.buffer_position() as usize;
        let event = reader.read_event().ok()?;
        let after = reader.buffer_position() as usize;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let empty = matches!(event, Event::Empty(_));
                if skip_depth.is_none() {
                    if e.name().as_ref() == b"w:rsids" {
                        if empty {
                            out.extend_from_slice(&xml_bytes[copied..before]);
                            copied = after;
                        } else {
                            skip_depth = Some(depth);
                            skip_start = before;
                        }
                    } else if memfind(&xml_bytes[before..after], b"w:rsid").is_some()
                        && let Some(tag) =
                            xml::strip_attributes(&xml_bytes[before..after], |n| n.starts_with(b"w:rsid"))
                    {
                        out.extend_from_slice(&xml_bytes[copied..before]);
                        out.extend_from_slice(&tag);
                        copied = after;
                    }
                }
                if !empty {
                    depth += 1;
                }
            }
            Event::End(_) => {
                depth = depth.checked_sub(1)?;
                if skip_depth == Some(depth) {
                    out.extend_from_slice(&xml_bytes[copied..skip_start]);
                    copied = after;
                    skip_depth = None;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    out.extend_from_slice(&xml_bytes[copied..]);
    (out.len() < xml_bytes.len()).then_some(out)
}

/// Excel records the folder a workbook was last saved in (`x15ac:absPath`, usually under the
/// user's profile) inside an `mc:AlternateContent`; remove that block.
pub(crate) fn remove_abs_path(xml_bytes: &[u8]) -> Option<Vec<u8>> {
    memfind(xml_bytes, b"absPath")?;
    let elements = xml::parse(xml_bytes).ok()?;
    let spans: Vec<_> = elements
        .iter()
        .enumerate()
        .filter(|(_, e)| e.local() == "absPath")
        .filter_map(|(i, _)| {
            let alt = ancestor(&elements, i, "AlternateContent")?;
            // Only when the block holds nothing but the path.
            let only_path = elements
                .iter()
                .enumerate()
                .filter(|(j, _)| is_descendant(&elements, *j, alt))
                .all(|(_, d)| matches!(d.local(), "Choice" | "absPath" | "Fallback"));
            only_path.then(|| elements[alt].span.clone())
        })
        .collect();
    (!spans.is_empty()).then(|| xml::remove_ranges(xml_bytes, spans))
}

fn ancestor(elements: &[Element], mut i: usize, local: &str) -> Option<usize> {
    while let Some(p) = elements[i].parent {
        if elements[p].local() == local {
            return Some(p);
        }
        i = p;
    }
    None
}

fn is_descendant(elements: &[Element], mut i: usize, of: usize) -> bool {
    while let Some(p) = elements[i].parent {
        if p == of {
            return true;
        }
        i = p;
    }
    false
}

/// Every reference in the package that does not resolve: internal relationship targets,
/// content-type overrides for missing parts, and parts without a content type.
pub(crate) fn dangling(names: &[String], read: &PartReader<'_>) -> BTreeSet<String> {
    let present: HashSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut out = BTreeSet::new();
    for name in names.iter().filter(|n| n.to_ascii_lowercase().ends_with(".rels")) {
        let Some(source) = source_of_rels(name) else { continue };
        let Some(xml) = read(name) else {
            out.insert(format!("{name}: unreadable"));
            continue;
        };
        match parse_rels(&xml) {
            Ok(rels) => {
                for r in rels.iter().filter(|r| !r.external) {
                    let target = resolve_target(&source, &r.target);
                    if !present.contains(&target.to_ascii_lowercase())
                        && !present.contains(&format!("{}/", target.to_ascii_lowercase()))
                    {
                        out.insert(format!("{name}: {} -> {target}", r.id));
                    }
                }
            }
            Err(e) => {
                out.insert(format!("{name}: {e}"));
            }
        }
    }
    match read(CONTENT_TYPES).map(|x| ContentTypes::parse(&x)) {
        Some(Ok(ct)) => {
            for part in ct.overrides.keys() {
                if !present.contains(part) {
                    out.insert(format!("{CONTENT_TYPES}: override for missing /{part}"));
                }
            }
            for name in names {
                let lower = name.to_ascii_lowercase();
                if !name.ends_with('/')
                    && lower != CONTENT_TYPES.to_ascii_lowercase()
                    && ct.content_type(name).is_none()
                {
                    out.insert(format!("{name}: no content type"));
                }
            }
        }
        Some(Err(e)) => {
            out.insert(format!("{CONTENT_TYPES}: {e}"));
        }
        None => {
            out.insert(format!("{CONTENT_TYPES} missing"));
        }
    }
    out
}

/// Page size in points and page count for the docs tile drawing.
pub(crate) fn page_info(names: &[String], read: &PartReader<'_>) -> Option<(f32, f32, u32)> {
    let lower: Vec<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    if lower.iter().any(|n| n == "word/document.xml") {
        let doc = read("word/document.xml")?;
        let (w, h) = last_attr_pair(&doc, b"<w:pgSz", b"w:w", b"w:h").unwrap_or((12240.0, 15840.0));
        let pages = read("docProps/app.xml").and_then(|x| element_number(&x, "Pages")).unwrap_or(1);
        return Some((w / 20.0, h / 20.0, pages.max(1)));
    }
    if lower.iter().any(|n| n == "ppt/presentation.xml") {
        let pres = read("ppt/presentation.xml")?;
        let (w, h) = last_attr_pair(&pres, b"<p:sldSz", b"cx", b"cy").unwrap_or((12_192_000.0, 6_858_000.0));
        let slides = lower.iter().filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml")).count();
        return Some((w / 12700.0, h / 12700.0, (slides as u32).max(1)));
    }
    if lower.iter().any(|n| n.starts_with("xl/")) {
        let sheets = lower.iter().filter(|n| n.starts_with("xl/worksheets/") && n.ends_with(".xml")).count();
        return Some((612.0, 792.0, (sheets as u32).max(1)));
    }
    None
}

/// The last `<tag ... a="x" ... b="y"` in a document (Word's final section governs the size).
fn last_attr_pair(xml: &[u8], tag: &[u8], a: &[u8], b: &[u8]) -> Option<(f32, f32)> {
    let mut pos = 0;
    let mut found = None;
    while let Some(i) = memfind(&xml[pos..], tag) {
        let start = pos + i;
        let end = start + memfind(&xml[start..], b">").unwrap_or(xml.len() - start);
        let t = &xml[start..end];
        if let (Some(x), Some(y)) = (attr_number(t, a), attr_number(t, b)) {
            found = Some((x, y));
        }
        pos = start + tag.len();
    }
    found.filter(|(x, y)| *x > 0.0 && *y > 0.0)
}

fn attr_number(tag: &[u8], name: &[u8]) -> Option<f32> {
    let mut pos = 0;
    while let Some(i) = memfind(&tag[pos..], name) {
        let at = pos + i;
        let preceded = at == 0 || tag[at - 1].is_ascii_whitespace();
        let rest = &tag[at + name.len()..];
        if preceded && rest.first() == Some(&b'=') && matches!(rest.get(1), Some(b'"' | b'\'')) {
            let quote = rest[1];
            let value = &rest[2..];
            let end = value.iter().position(|&c| c == quote)?;
            return std::str::from_utf8(&value[..end]).ok()?.trim().parse().ok();
        }
        pos = at + name.len();
    }
    None
}

fn element_number(xml_bytes: &[u8], local: &str) -> Option<u32> {
    xml::parse(xml_bytes).ok()?.iter().find(|e| e.local() == local)?.text.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rels_names_and_resolution() {
        assert_eq!(source_of_rels("word/_rels/document.xml.rels").unwrap(), "word/document.xml");
        assert_eq!(source_of_rels("_rels/.rels").unwrap(), "");
        assert_eq!(resolve_target("word/document.xml", "media/image1.png"), "word/media/image1.png");
        assert_eq!(resolve_target("ppt/slides/slide1.xml", "../media/a%20b.jpeg"), "ppt/media/a b.jpeg");
        assert_eq!(resolve_target("", "/docProps/core.xml"), "docProps/core.xml");
        assert_eq!(resolve_target("", "docProps/thumbnail.jpeg"), "docProps/thumbnail.jpeg");
    }

    #[test]
    fn rsids_are_removed_but_text_and_para_ids_stay() {
        let xml = br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:w14="x"><w:body><w:p w:rsidR="00AB12CD" w14:paraId="1A2B3C4D" w:rsidRDefault="00EF"><w:r w:rsidRPr="0012"><w:t xml:space="preserve"> w:rsidR="text stays" </w:t></w:r></w:p></w:body></w:document>"#;
        let out = String::from_utf8(strip_rsids(xml).unwrap()).unwrap();
        assert!(out.contains(r#"<w:p w14:paraId="1A2B3C4D">"#), "{out}");
        assert!(out.contains("<w:r>"));
        assert!(out.contains(r#"<w:t xml:space="preserve"> w:rsidR="text stays" </w:t>"#));
        assert!(xml::parse(out.as_bytes()).is_ok());
        let settings = br#"<w:settings xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:zoom w:percent="100"/><w:rsids><w:rsidRoot w:val="00A1"/><w:rsid w:val="00A1"/></w:rsids><w:compat/></w:settings>"#;
        let out = String::from_utf8(strip_rsids(settings).unwrap()).unwrap();
        assert_eq!(
            out,
            r#"<w:settings xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:zoom w:percent="100"/><w:compat/></w:settings>"#
        );
        assert!(strip_rsids(b"<w:document xmlns:w=\"other\"><w:p w:rsidR=\"1\"/></w:document>").is_none());
    }

    #[test]
    fn abs_path_block_is_removed() {
        let xml = br#"<workbook xmlns:mc="m" xmlns:x15ac="x"><fileVersion/><mc:AlternateContent><mc:Choice Requires="x15"><x15ac:absPath url="C:\Users\ann\Desktop\"/></mc:Choice></mc:AlternateContent><bookViews/></workbook>"#;
        let out = String::from_utf8(remove_abs_path(xml).unwrap()).unwrap();
        assert_eq!(out, r#"<workbook xmlns:mc="m" xmlns:x15ac="x"><fileVersion/><bookViews/></workbook>"#);
    }

    #[test]
    fn page_info_from_parts() {
        let names = vec!["word/document.xml".to_owned(), "docProps/app.xml".to_owned()];
        let read = |n: &str| -> Option<Vec<u8>> {
            match n {
                "word/document.xml" => Some(br#"<w:document><w:sectPr><w:pgSz w:w="16838" w:h="11906" w:orient="landscape"/></w:sectPr></w:document>"#.to_vec()),
                "docProps/app.xml" => Some(b"<Properties><Pages>7</Pages></Properties>".to_vec()),
                _ => None,
            }
        };
        let (w, h, p) = page_info(&names, &read).unwrap();
        assert!((w - 841.9).abs() < 0.1 && (h - 595.3).abs() < 0.1 && p == 7);
    }
}
