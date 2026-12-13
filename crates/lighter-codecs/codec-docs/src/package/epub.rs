//! EPUB (OCF): container, package document manifest, validation and reading-order length.

use std::collections::{BTreeSet, HashSet};

use crate::xml;

use super::opc::{PartReader, StripPlan, percent_decode, resolve_target};

pub(crate) const CONTAINER: &str = "META-INF/container.xml";

/// Store-purchase records and reader bookmarks some tools add; they are not part of the book.
const PERSONAL_FILES: &[&str] =
    &["itunesmetadata.plist", "itunesmetadata-original.plist", "itunesartwork", "meta-inf/calibre_bookmarks.txt"];

/// Package document path from the container.
fn rootfile(read: &PartReader<'_>) -> Option<String> {
    let container = read(CONTAINER)?;
    let elements = xml::parse(&container).ok()?;
    let path = elements.iter().find(|e| e.local() == "rootfile")?.attr("full-path")?;
    Some(percent_decode(path))
}

struct Opf {
    path: String,
    /// Manifest items resolved to package paths.
    items: Vec<String>,
    spine: usize,
}

fn opf(read: &PartReader<'_>) -> Result<Opf, String> {
    let path = rootfile(read).ok_or("container.xml names no package document")?;
    let xml_bytes = read(&path).ok_or_else(|| format!("package document {path} is missing"))?;
    let elements = xml::parse(&xml_bytes)?;
    let items = elements
        .iter()
        .filter(|e| e.local() == "item")
        .filter_map(|e| e.attr("href"))
        .filter(|href| !href.contains("://"))
        .map(|href| resolve_target(&path, href))
        .collect();
    let spine = elements.iter().filter(|e| e.local() == "itemref").count();
    Ok(Opf { path, items, spine })
}

pub(crate) fn plan_strip(names: &[String], read: &PartReader<'_>) -> StripPlan {
    let mut plan = StripPlan::default();
    let manifest: HashSet<String> =
        opf(read).map(|o| o.items.iter().map(|i| i.to_ascii_lowercase()).collect()).unwrap_or_default();
    for name in names {
        let lower = name.to_ascii_lowercase();
        if PERSONAL_FILES.contains(&lower.as_str()) && !manifest.contains(&lower) {
            plan.drop.insert(lower);
        }
    }
    plan
}

/// The package document and every manifest item must exist.
pub(crate) fn dangling(names: &[String], read: &PartReader<'_>) -> BTreeSet<String> {
    let present: HashSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut out = BTreeSet::new();
    match opf(read) {
        Ok(opf) => {
            for item in opf.items {
                if !present.contains(&item.to_ascii_lowercase()) {
                    out.insert(format!("{}: missing {item}", opf.path));
                }
            }
        }
        Err(e) => {
            out.insert(e);
        }
    }
    out
}

/// EPUB pages reflow; the tile uses a 3:4 reader page and the spine length.
pub(crate) fn page_info(read: &PartReader<'_>) -> Option<(f32, f32, u32)> {
    let spine = opf(read).map(|o| o.spine).unwrap_or(1);
    Some((432.0, 576.0, (spine as u32).max(1)))
}
