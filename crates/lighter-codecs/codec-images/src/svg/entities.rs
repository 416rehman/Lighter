//! Bounds DTD entity expansion before the XML parser runs ("billion laughs" and quadratic
//! blow-up). `roxmltree` limits nesting depth and references per top-level reference, but a body
//! with many references to a large entity can still expand to gigabytes.

use std::collections::HashMap;

use lighter_plugin_sdk::CodecError;

/// Deepest entity nesting evaluated (matches roxmltree's own limit).
const MAX_NESTING: usize = 10;

/// Rejects documents whose entity references would expand to more than `limit` bytes.
pub(crate) fn check(text: &str, limit: usize) -> Result<(), CodecError> {
    let Some(doctype) = text.find("<!DOCTYPE") else { return Ok(()) };
    let Some((subset, body_start)) = internal_subset(text, doctype) else { return Ok(()) };
    let entities = declarations(subset);
    if entities.is_empty() {
        return Ok(());
    }
    let mut memo: HashMap<&str, usize> = HashMap::new();
    let body = &text[body_start..];
    let mut total = body.len();
    for name in references(body) {
        let expanded = expanded_len(name, &entities, &mut memo, 0)?;
        total = total.saturating_add(expanded);
        if total > limit {
            return Err(too_large(limit));
        }
    }
    Ok(())
}

fn too_large(limit: usize) -> CodecError {
    CodecError::LimitExceeded(format!(
        "DTD entity references would expand the SVG beyond {} MB (entity expansion attack)",
        limit / 1_000_000
    ))
}

/// The text between `[` and `]` of the DOCTYPE and the offset just after the DOCTYPE.
fn internal_subset(text: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    let mut i = start + "<!DOCTYPE".len();
    let mut quote = None;
    let mut subset_start = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'[' if subset_start.is_none() => subset_start = Some(i + 1),
                b']' if subset_start.is_some() => {
                    let s = subset_start?;
                    let end = text[i..].find('>')? + i + 1;
                    return Some((&text[s..i], end));
                }
                b'>' if subset_start.is_none() => return None,
                _ => {}
            },
        }
        // Inside the subset, skip comments so `]` or quotes in them do not confuse the scan.
        if quote.is_none() && subset_start.is_some() && text[i..].starts_with("<!--") {
            i += text[i..].find("-->").map_or(bytes.len(), |e| e + 3);
            continue;
        }
        i += 1;
    }
    None
}

/// General entity declarations: name → literal replacement text.
fn declarations(subset: &str) -> HashMap<&str, &str> {
    let mut out = HashMap::new();
    let mut rest = subset;
    while let Some(pos) = rest.find("<!ENTITY") {
        rest = &rest[pos + "<!ENTITY".len()..];
        let decl = rest.trim_start();
        if decl.starts_with('%') {
            continue;
        }
        let name_end = decl.find(|c: char| c.is_whitespace()).unwrap_or(decl.len());
        let name = &decl[..name_end];
        let after = decl[name_end..].trim_start();
        let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else { continue };
        let value = &after[1..];
        let Some(end) = value.find(quote) else { continue };
        out.entry(name).or_insert(&value[..end]);
    }
    out
}

/// Names of `&name;` references (character references and predefined entities excluded).
fn references(s: &str) -> impl Iterator<Item = &str> {
    s.match_indices('&').filter_map(move |(i, _)| {
        let rest = &s[i + 1..];
        let end = rest.find(';')?;
        let name = &rest[..end];
        let valid = !name.is_empty()
            && !name.starts_with('#')
            && !matches!(name, "amp" | "lt" | "gt" | "quot" | "apos")
            && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'));
        valid.then_some(name)
    })
}

fn expanded_len<'a>(
    name: &'a str,
    entities: &HashMap<&'a str, &'a str>,
    memo: &mut HashMap<&'a str, usize>,
    depth: usize,
) -> Result<usize, CodecError> {
    if let Some(&n) = memo.get(name) {
        return Ok(n);
    }
    let Some(value) = entities.get(name) else { return Ok(name.len() + 2) };
    if depth > MAX_NESTING {
        return Err(CodecError::LimitExceeded("DTD entities are nested more than 10 levels deep".into()));
    }
    let mut len = value.len();
    for inner in references(value) {
        len = len.saturating_sub(inner.len() + 2);
        len = len.saturating_add(expanded_len(inner, entities, memo, depth + 1)?);
    }
    memo.insert(name, len);
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billion_laughs_is_rejected() {
        let mut dtd = String::from("<!DOCTYPE svg [<!ENTITY lol \"lol\">");
        for i in 1..10 {
            let prev = if i == 1 { "lol".to_owned() } else { format!("lol{}", i - 1) };
            dtd.push_str(&format!("<!ENTITY lol{i} \"{}\">", format!("&{prev};").repeat(10)));
        }
        dtd.push_str("]>");
        let doc = format!("{dtd}<svg><text>&lol9;</text></svg>");
        assert!(matches!(check(&doc, 64 << 20), Err(CodecError::LimitExceeded(_))));
    }

    #[test]
    fn quadratic_blowup_is_rejected() {
        let big = "x".repeat(100_000);
        let doc = format!("<!DOCTYPE svg [<!ENTITY a \"{big}\">]><svg>{}</svg>", "&a;".repeat(2_000));
        assert!(matches!(check(&doc, 64 << 20), Err(CodecError::LimitExceeded(_))));
    }

    #[test]
    fn illustrator_entities_are_fine() {
        let doc = r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd" [
            <!ENTITY ns_svg "http://www.w3.org/2000/svg">
            <!-- ] comment -->
            <!ENTITY ns_xlink "http://www.w3.org/1999/xlink">
        ]><svg xmlns="&ns_svg;" xmlns:xlink="&ns_xlink;"/>"#;
        assert!(check(doc, 1 << 20).is_ok());
        assert!(check("<svg>&amp;&#38;</svg>", 10).is_ok());
    }
}
