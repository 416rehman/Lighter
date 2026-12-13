//! Byte-preserving XML helpers. Parts are never re-serialized: edits splice the original bytes,
//! so everything we do not touch (whitespace, `xml:space`, namespaces, entity spellings) stays
//! exactly as written.

use std::ops::Range;

use quick_xml::Reader;
use quick_xml::events::Event;

/// Parts above this size are not loaded into the element table.
const MAX_TABLE_XML: usize = 32 << 20;

/// One element of a small XML part.
#[derive(Debug, Clone)]
pub(crate) struct Element {
    /// Qualified name as written (`dc:creator`).
    pub name: String,
    pub attrs: Vec<(String, String)>,
    /// Byte range of the whole element, start tag through end tag.
    pub span: Range<usize>,
    pub parent: Option<usize>,
    /// Direct character data (entities unescaped).
    pub text: String,
}

impl Element {
    pub(crate) fn local(&self) -> &str {
        local_name(&self.name)
    }

    /// Attribute by local name (prefix ignored).
    pub(crate) fn attr(&self, local: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| local_name(k) == local).map(|(_, v)| v.as_str())
    }
}

pub(crate) fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// Parses a part into a flat element table in document order.
pub(crate) fn parse(xml: &[u8]) -> Result<Vec<Element>, String> {
    if xml.len() > MAX_TABLE_XML {
        return Err(format!("XML part of {} bytes is too large to edit", xml.len()));
    }
    let mut reader = Reader::from_reader(xml);
    let config = reader.config_mut();
    config.trim_text(false);
    config.check_end_names = true;
    config.expand_empty_elements = false;
    let mut elements: Vec<Element> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    loop {
        let before = reader.buffer_position() as usize;
        let event =
            reader.read_event().map_err(|e| format!("malformed XML at byte {}: {e}", reader.error_position()))?;
        let after = reader.buffer_position() as usize;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let mut attrs = Vec::new();
                for a in e.attributes().with_checks(false) {
                    let a = a.map_err(|e| format!("malformed attribute: {e}"))?;
                    let key = String::from_utf8_lossy(a.key.as_ref()).into_owned();
                    let value = a.unescape_value().map_err(|e| format!("malformed attribute value: {e}"))?.into_owned();
                    attrs.push((key, value));
                }
                let empty = matches!(event, Event::Empty(_));
                elements.push(Element {
                    name,
                    attrs,
                    span: before..after,
                    parent: stack.last().copied(),
                    text: String::new(),
                });
                if !empty {
                    stack.push(elements.len() - 1);
                }
            }
            Event::End(_) => {
                let open = stack.pop().ok_or("unbalanced end tag")?;
                elements[open].span.end = after;
            }
            Event::Text(t) => {
                if let Some(&open) = stack.last() {
                    let text = t.decode().map_err(|e| format!("bad text: {e}"))?;
                    let unescaped = quick_xml::escape::unescape(&text).map_err(|e| format!("bad entity: {e}"))?;
                    elements[open].text.push_str(&unescaped);
                }
            }
            Event::GeneralRef(r) => {
                if let Some(&open) = stack.last() {
                    let name = String::from_utf8_lossy(r.as_ref()).into_owned();
                    let resolved = match name.as_str() {
                        "amp" => "&".to_owned(),
                        "lt" => "<".to_owned(),
                        "gt" => ">".to_owned(),
                        "quot" => "\"".to_owned(),
                        "apos" => "'".to_owned(),
                        n if n.starts_with("#x") => u32::from_str_radix(&n[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                            .map(String::from)
                            .unwrap_or_default(),
                        n if n.starts_with('#') => {
                            n[1..].parse::<u32>().ok().and_then(char::from_u32).map(String::from).unwrap_or_default()
                        }
                        _ => String::new(),
                    };
                    elements[open].text.push_str(&resolved);
                }
            }
            Event::CData(c) => {
                if let Some(&open) = stack.last() {
                    elements[open].text.push_str(&String::from_utf8_lossy(&c));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("XML ends inside an element".into());
    }
    Ok(elements)
}

/// Removes byte ranges (nested and overlapping ranges collapse into their union).
pub(crate) fn remove_ranges(xml: &[u8], mut ranges: Vec<Range<usize>>) -> Vec<u8> {
    ranges.sort_by_key(|r| r.start);
    let mut out = Vec::with_capacity(xml.len());
    let mut pos = 0;
    for r in ranges {
        let start = r.start.max(pos).min(xml.len());
        let end = r.end.min(xml.len());
        if end <= start {
            pos = pos.max(end);
            continue;
        }
        out.extend_from_slice(&xml[pos..start]);
        pos = end;
    }
    out.extend_from_slice(&xml[pos.min(xml.len())..]);
    out
}

/// Rewrites one start (or empty) tag without the attributes `drop` selects. Returns `None` when
/// nothing was removed or the tag is not well-formed.
pub(crate) fn strip_attributes(tag: &[u8], drop: impl Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
    if tag.first() != Some(&b'<') {
        return None;
    }
    let mut i = 1;
    while i < tag.len() && !tag[i].is_ascii_whitespace() && tag[i] != b'>' && tag[i] != b'/' {
        i += 1;
    }
    let mut out = tag[..i].to_vec();
    let mut changed = false;
    loop {
        let ws_start = i;
        while i < tag.len() && tag[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= tag.len() {
            return None;
        }
        if tag[i] == b'>' || tag[i] == b'/' {
            out.extend_from_slice(&tag[ws_start..]);
            break;
        }
        let name_start = i;
        while i < tag.len() && tag[i] != b'=' && !tag[i].is_ascii_whitespace() {
            i += 1;
        }
        let name = &tag[name_start..i];
        while i < tag.len() && tag[i].is_ascii_whitespace() {
            i += 1;
        }
        if tag.get(i) != Some(&b'=') {
            return None;
        }
        i += 1;
        while i < tag.len() && tag[i].is_ascii_whitespace() {
            i += 1;
        }
        let quote = *tag.get(i)?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        i += 1;
        while i < tag.len() && tag[i] != quote {
            i += 1;
        }
        if i >= tag.len() {
            return None;
        }
        i += 1;
        if drop(name) {
            changed = true;
        } else {
            out.extend_from_slice(&tag[ws_start..i]);
        }
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_table_and_spans() {
        let xml = br#"<?xml version="1.0"?><cp:coreProperties xmlns:cp="x" xmlns:dc="d"><dc:creator>Ann &amp; Bo</dc:creator><dc:title>T</dc:title><x a="1"/></cp:coreProperties>"#;
        let els = parse(xml).unwrap();
        assert_eq!(els.len(), 4);
        let creator = els.iter().find(|e| e.local() == "creator").unwrap();
        assert_eq!(creator.text, "Ann & Bo");
        assert_eq!(&xml[creator.span.clone()], b"<dc:creator>Ann &amp; Bo</dc:creator>");
        assert_eq!(creator.parent, Some(0));
        let x = els.iter().find(|e| e.local() == "x").unwrap();
        assert_eq!(x.attr("a"), Some("1"));
        let stripped = remove_ranges(xml, vec![creator.span.clone()]);
        assert!(!String::from_utf8(stripped).unwrap().contains("creator"));
    }

    #[test]
    fn malformed_is_an_error() {
        assert!(parse(b"<a><b></a>").is_err());
        assert!(parse(b"<a>").is_err());
        assert!(parse(b"<a x=1/>").is_err());
    }

    #[test]
    fn attribute_stripping_preserves_the_rest() {
        let tag = br#"<w:p w:rsidR="00A1" w14:paraId="1F"  w:rsidRDefault='00B2'>"#;
        let out = strip_attributes(tag, |n| n.starts_with(b"w:rsid")).unwrap();
        assert_eq!(out, br#"<w:p w14:paraId="1F">"#);
        let empty = br#"<w:r w:rsidRPr="1"/>"#;
        assert_eq!(strip_attributes(empty, |n| n.starts_with(b"w:rsid")).unwrap(), b"<w:r/>");
        assert!(strip_attributes(b"<w:p>", |_| true).is_none());
        assert!(strip_attributes(b"<w:p a=\"1", |_| true).is_none());
    }
}
