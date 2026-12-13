//! Decoding SVG bytes to UTF-8 text (UTF-8 with or without BOM, UTF-16 with BOM, and the
//! single-byte encodings old exporters declare).

use std::borrow::Cow;

use lighter_plugin_sdk::CodecError;

/// Windows-1252 code points for bytes 0x80-0x9F (undefined bytes map to C1 controls as browsers do).
const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D, 0x017D,
    0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D,
    0x017E, 0x0178,
];

/// Returns the document as UTF-8 text without a BOM.
pub(crate) fn decode(bytes: &[u8]) -> Result<Cow<'_, str>, CodecError> {
    if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return utf8(rest).map(Cow::Borrowed);
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        return utf16(rest, u16::from_le_bytes).map(Cow::Owned);
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFE\xFF") {
        return utf16(rest, u16::from_be_bytes).map(Cow::Owned);
    }
    match declared_encoding(bytes).as_deref() {
        None | Some("utf-8" | "utf8" | "us-ascii" | "ascii") => utf8(bytes).map(Cow::Borrowed),
        Some("iso-8859-1" | "latin1" | "latin-1" | "iso8859-1" | "l1") => {
            Ok(Cow::Owned(bytes.iter().map(|&b| char::from(b)).collect()))
        }
        Some("windows-1252" | "cp1252" | "x-cp1252") => Ok(Cow::Owned(
            bytes
                .iter()
                .map(|&b| match b {
                    0x80..=0x9F => char::from_u32(u32::from(CP1252_HIGH[usize::from(b - 0x80)])).unwrap_or('\u{FFFD}'),
                    _ => char::from(b),
                })
                .collect(),
        )),
        Some(other) => Err(CodecError::Unsupported(format!(
            "the document declares encoding {other:?}; re-save it as UTF-8 to optimize it"
        ))),
    }
}

fn utf8(bytes: &[u8]) -> Result<&str, CodecError> {
    std::str::from_utf8(bytes).map_err(|e| {
        CodecError::Corrupt(format!("the SVG is not valid UTF-8 (invalid byte at offset {})", e.valid_up_to()))
    })
}

fn utf16(bytes: &[u8], read: fn([u8; 2]) -> u16) -> Result<String, CodecError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(CodecError::Corrupt("UTF-16 SVG has an odd number of bytes".into()));
    }
    let units = bytes.chunks_exact(2).map(|c| read([c[0], c[1]]));
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|_| CodecError::Corrupt("UTF-16 SVG contains an unpaired surrogate".into()))
}

/// The lowercase `encoding` of a leading `<?xml ...?>` declaration.
fn declared_encoding(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(256)];
    let trimmed = head.trim_ascii_start();
    let decl_end = trimmed.strip_prefix(b"<?xml")?.windows(2).position(|w| w == b"?>")?;
    let decl = std::str::from_utf8(&trimmed[5..5 + decl_end]).ok()?;
    let pos = decl.find("encoding")?;
    let rest = decl[pos + 8..].trim_start().strip_prefix('=')?.trim_start();
    let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let value = &rest[1..];
    let end = value.find(quote)?;
    Some(value[..end].trim().to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_supported_encodings() {
        assert_eq!(decode(b"\xEF\xBB\xBF<svg/>").unwrap(), "<svg/>");
        let utf16le: Vec<u8> =
            [0xFF, 0xFE].into_iter().chain("<svg/>".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(decode(&utf16le).unwrap(), "<svg/>");
        let latin1 = b"<?xml version='1.0' encoding='ISO-8859-1'?><svg><text>\xE9</text></svg>";
        assert!(decode(latin1).unwrap().contains('é'));
        let cp = b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><svg><text>\x80</text></svg>";
        assert!(decode(cp).unwrap().contains('€'));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(matches!(decode(b"<svg>\xFF</svg>"), Err(CodecError::Corrupt(_))));
        assert!(matches!(decode(b"<?xml version='1.0' encoding='Shift_JIS'?><svg/>"), Err(CodecError::Unsupported(_))));
        assert!(matches!(decode(b"\xFF\xFE<"), Err(CodecError::Corrupt(_))));
    }
}
