//! Header sniffing for SVG text and gzip-compressed SVGZ.

use super::gzip;

/// Confidence for a document whose root element is `<svg>`. Text formats stay ≤ 120 so binary
/// magic always wins.
const TEXT_ROOT: u8 = 120;
/// `<svg` appears, but the prolog was cut off by the 4 KiB header before the root.
const TEXT_PROBABLE: u8 = 70;
/// Gzip magic whose decompressed prefix is an SVG document.
const SVGZ: u8 = 230;

pub(crate) fn sniff(header: &[u8]) -> u8 {
    if header.starts_with(&gzip::MAGIC) {
        let prefix = gzip::decompress_prefix(header, 4096);
        return if text(&prefix) > 0 { SVGZ } else { 0 };
    }
    text(header)
}

fn text(header: &[u8]) -> u8 {
    let decoded;
    let bytes: &[u8] = if header.starts_with(b"\xFF\xFE") || header.starts_with(b"\xFE\xFF") {
        let le = header[0] == 0xFF;
        let units = header[2..]
            .chunks_exact(2)
            .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) });
        decoded = char::decode_utf16(units).map(|c| c.unwrap_or('\u{FFFD}')).collect::<String>();
        decoded.as_bytes()
    } else {
        header.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(header)
    };
    match root_element(bytes) {
        Root::Svg => TEXT_ROOT,
        Root::Other => 0,
        Root::Truncated if contains(bytes, b"<svg") => TEXT_PROBABLE,
        Root::Truncated => 0,
    }
}

enum Root {
    Svg,
    Other,
    Truncated,
}

/// Skips the XML prolog (declaration, comments, processing instructions, DOCTYPE, whitespace)
/// and classifies the first element.
fn root_element(mut s: &[u8]) -> Root {
    loop {
        s = s.trim_ascii_start();
        if s.is_empty() {
            return Root::Truncated;
        }
        if s.starts_with(b"<?") {
            match find(s, b"?>") {
                Some(i) => s = &s[i + 2..],
                None => return Root::Truncated,
            }
        } else if s.starts_with(b"<!--") {
            match find(&s[4..], b"-->") {
                Some(i) => s = &s[4 + i + 3..],
                None => return Root::Truncated,
            }
        } else if s.starts_with(b"<!DOCTYPE") {
            match doctype_end(s) {
                Some(i) => s = &s[i..],
                None => return Root::Truncated,
            }
        } else if let Some(rest) = s.strip_prefix(b"<") {
            let end = rest.iter().position(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/');
            let Some(end) = end else { return Root::Truncated };
            let qname = &rest[..end];
            let local = qname.iter().rposition(|&b| b == b':').map_or(qname, |i| &qname[i + 1..]);
            return if local == b"svg" { Root::Svg } else { Root::Other };
        } else {
            return Root::Other;
        }
    }
}

fn doctype_end(s: &[u8]) -> Option<usize> {
    let mut quote = None;
    let mut depth = 0usize;
    for (i, &b) in s.iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'[' => depth += 1,
                b']' => depth = depth.saturating_sub(1),
                b'>' if depth == 0 => return Some(i + 1),
                _ => {}
            },
        }
    }
    None
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    find(hay, needle).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn text_roots() {
        assert_eq!(sniff(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), TEXT_ROOT);
        assert_eq!(
            sniff(b"\xEF\xBB\xBF<?xml version='1.0'?>\n<!-- x --><!DOCTYPE svg [<!ENTITY a '>'>]>\n<svg>"),
            TEXT_ROOT
        );
        assert_eq!(sniff(b"<svg:svg xmlns:svg='http://www.w3.org/2000/svg'>"), TEXT_ROOT);
        assert_eq!(sniff(b"<?xml version='1.0'?><html><svg/></html>"), 0);
        assert_eq!(sniff(b"<svgfoo/>"), 0);
        assert_eq!(sniff(b"{\"svg\": 1}"), 0);
        assert_eq!(sniff(b""), 0);
        let mut long = b"<!-- ".to_vec();
        long.extend(std::iter::repeat_n(b'x', 5000));
        assert_eq!(sniff(&long[..4096]), 0);
        let utf16: Vec<u8> =
            [0xFF, 0xFE].into_iter().chain("<svg/>".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(sniff(&utf16), TEXT_ROOT);
    }

    #[test]
    fn svgz_needs_svg_inside() {
        let gz = |data: &[u8]| {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        };
        assert_eq!(sniff(&gz(b"<?xml version='1.0'?><svg xmlns='http://www.w3.org/2000/svg'/>")), SVGZ);
        assert_eq!(sniff(&gz(b"just some text")), 0);
        let big = gz(&[b"<svg>".as_slice(), &vec![b'a'; 100_000]].concat());
        assert_eq!(sniff(&big[..big.len().min(4096)]), SVGZ);
    }
}
