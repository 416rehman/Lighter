//! OpenDocument packages: manifest, personal metadata, validation and page size.

use std::collections::{BTreeSet, HashSet};

use crate::sniff::memfind;
use crate::xml;

use super::opc::{PartReader, StripPlan, percent_decode, remove_elements};

pub(crate) const MANIFEST: &str = "META-INF/manifest.xml";
const THUMBNAIL_DIR: &str = "thumbnails/";

/// `manifest:file-entry` full paths (relative to the package root).
fn manifest_paths(xml_bytes: &[u8]) -> Result<Vec<(String, std::ops::Range<usize>)>, String> {
    Ok(xml::parse(xml_bytes)?
        .into_iter()
        .filter(|e| e.local() == "file-entry")
        .filter_map(|e| e.attr("full-path").map(|p| (percent_decode(p), e.span.clone())))
        .collect())
}

/// Removes the preview thumbnail, author/printer fields and stored printer settings.
pub(crate) fn plan_strip(names: &[String], read: &PartReader<'_>) -> StripPlan {
    let mut plan = StripPlan::default();
    let thumbnails: Vec<String> = names
        .iter()
        .filter(|n| n.to_ascii_lowercase().starts_with(THUMBNAIL_DIR))
        .map(|n| n.to_ascii_lowercase())
        .collect();
    if !thumbnails.is_empty() {
        if let Some(manifest) = read(MANIFEST)
            && let Ok(entries) = manifest_paths(&manifest)
        {
            let spans: Vec<_> = entries
                .iter()
                .filter(|(p, _)| p.to_ascii_lowercase().starts_with(THUMBNAIL_DIR))
                .map(|(_, s)| s.clone())
                .collect();
            if !spans.is_empty() {
                plan.replace.insert(MANIFEST.to_ascii_lowercase(), xml::remove_ranges(&manifest, spans));
            }
        }
        plan.drop.extend(thumbnails);
    }
    if let Some(edited) =
        read("meta.xml").and_then(|x| remove_elements(&x, &["initial-creator", "creator", "printed-by"]))
    {
        plan.replace.insert("meta.xml".into(), edited);
    }
    if let Some(settings) = read("settings.xml")
        && let Ok(elements) = xml::parse(&settings)
    {
        let spans: Vec<_> = elements
            .iter()
            .filter(|e| e.local() == "config-item" && matches!(e.attr("name"), Some("PrinterName" | "PrinterSetup")))
            .map(|e| e.span.clone())
            .collect();
        if !spans.is_empty() {
            plan.replace.insert("settings.xml".into(), xml::remove_ranges(&settings, spans));
        }
    }
    plan
}

/// Manifest entries whose files are missing.
pub(crate) fn dangling(names: &[String], read: &PartReader<'_>) -> BTreeSet<String> {
    let present: HashSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut out = BTreeSet::new();
    match read(MANIFEST).map(|m| manifest_paths(&m)) {
        Some(Ok(entries)) => {
            for (path, _) in entries {
                if path == "/" || path.ends_with('/') {
                    continue;
                }
                if !present.contains(&path.to_ascii_lowercase()) {
                    out.insert(format!("{MANIFEST}: missing {path}"));
                }
            }
        }
        Some(Err(e)) => {
            out.insert(format!("{MANIFEST}: {e}"));
        }
        None => {}
    }
    out
}

/// Page size (points) from the first page layout and the page count from the statistics.
pub(crate) fn page_info(names: &[String], read: &PartReader<'_>) -> Option<(f32, f32, u32)> {
    let has = |n: &str| names.iter().any(|x| x.eq_ignore_ascii_case(n));
    let (mut w, mut h) = (595.3, 841.9);
    if has("styles.xml")
        && let Some(styles) = read("styles.xml")
        && let Ok(elements) = xml::parse(&styles)
        && let Some(layout) = elements.iter().find(|e| e.local() == "page-layout-properties")
        && let (Some(pw), Some(ph)) =
            (layout.attr("page-width").and_then(length_pt), layout.attr("page-height").and_then(length_pt))
        && pw > 0.0
        && ph > 0.0
    {
        (w, h) = (pw as f32, ph as f32);
    }
    let mut pages = read("meta.xml")
        .and_then(|m| xml::parse(&m).ok())
        .and_then(|els| {
            els.iter().find(|e| e.local() == "document-statistic").and_then(|e| e.attr("page-count")?.parse().ok())
        })
        .unwrap_or(0u32);
    if pages == 0
        && let Some(content) = read("content.xml")
    {
        pages = count(&content, b"<draw:page ").max(count(&content, b"<table:table ")) as u32;
    }
    Some((w, h, pages.max(1)))
}

fn count(hay: &[u8], needle: &[u8]) -> usize {
    let mut n = 0;
    let mut pos = 0;
    while let Some(i) = memfind(&hay[pos..], needle) {
        n += 1;
        pos += i + needle.len();
    }
    n
}

/// An ODF/CSS length in points (`21.001cm`, `8.5in`, `612pt`). Percentages are not lengths.
pub(crate) fn length_pt(s: &str) -> Option<f64> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic())?;
    let (num, unit) = s.split_at(split);
    let v: f64 = num.trim().parse().ok()?;
    let factor = match unit.to_ascii_lowercase().as_str() {
        "pt" => 1.0,
        "in" => 72.0,
        "cm" => 72.0 / 2.54,
        "mm" => 72.0 / 25.4,
        "pc" => 12.0,
        "px" => 0.75,
        _ => return None,
    };
    let pt = v * factor;
    (pt.is_finite() && pt >= 0.0).then_some(pt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths() {
        assert!((length_pt("21cm").unwrap() - 595.27).abs() < 0.01);
        assert_eq!(length_pt("1in"), Some(72.0));
        assert_eq!(length_pt("50%"), None);
        assert_eq!(length_pt("abc"), None);
    }

    #[test]
    fn strip_removes_thumbnail_and_authors() {
        let names: Vec<String> = ["mimetype", "content.xml", "meta.xml", "Thumbnails/thumbnail.png", MANIFEST]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let read = |n: &str| -> Option<Vec<u8>> {
            match n {
                MANIFEST => Some(br#"<manifest:manifest xmlns:manifest="m"><manifest:file-entry manifest:full-path="/" manifest:media-type="x"/><manifest:file-entry manifest:full-path="Thumbnails/thumbnail.png" manifest:media-type="image/png"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#.to_vec()),
                "meta.xml" => Some(br#"<office:document-meta xmlns:office="o" xmlns:meta="m" xmlns:dc="d"><office:meta><meta:initial-creator>Ann</meta:initial-creator><dc:creator>Bo</dc:creator><dc:title>Keep</dc:title></office:meta></office:document-meta>"#.to_vec()),
                _ => None,
            }
        };
        let plan = plan_strip(&names, &read);
        assert!(plan.drop.contains("thumbnails/thumbnail.png"));
        let manifest = String::from_utf8(plan.replace[&MANIFEST.to_ascii_lowercase()].clone()).unwrap();
        assert!(!manifest.contains("Thumbnails") && manifest.contains("content.xml"));
        let meta = String::from_utf8(plan.replace["meta.xml"].clone()).unwrap();
        assert!(!meta.contains("Ann") && !meta.contains("Bo") && meta.contains("Keep"));
    }
}
