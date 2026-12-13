//! Header sniffing. PDF: `%PDF-` within the first KiB. Packages: the local file headers that fit
//! in the 4 KiB header (`[Content_Types].xml` main part type, the ODF/EPUB `mimetype` entry).

/// Package formats routed by the docs codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageFormat {
    Docx,
    Xlsx,
    Pptx,
    Odt,
    Ods,
    Odp,
    Odg,
    Epub,
}

impl PackageFormat {
    fn family(self) -> Family {
        match self {
            PackageFormat::Docx | PackageFormat::Xlsx | PackageFormat::Pptx => Family::Ooxml,
            PackageFormat::Odt | PackageFormat::Ods | PackageFormat::Odp | PackageFormat::Odg => Family::Odf,
            PackageFormat::Epub => Family::Epub,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Ooxml,
    Odf,
    Epub,
}

/// What the header revealed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Guess {
    /// The format is certain (main content type or `mimetype`).
    Exact(PackageFormat, u8),
    /// Only the family is known; every codec of the family answers equally and the registry's
    /// extension tie-break picks the label.
    Family(Family, u8),
}

/// Certain identification.
const EXACT: u8 = 250;
/// Identified from part names (`word/`, `ppt/`, `xl/`).
const BY_PART_NAME: u8 = 235;
/// Known to be a document package but not which kind. Above a generic ZIP match.
const BY_FAMILY: u8 = 210;

pub(crate) fn pdf(header: &[u8]) -> u8 {
    let window = &header[..header.len().min(1024)];
    match memfind(window, b"%PDF-") {
        Some(0) => 250,
        Some(_) => 230,
        None => 0,
    }
}

pub(crate) fn package(header: &[u8], format: PackageFormat) -> u8 {
    match guess(header) {
        Some(Guess::Exact(f, confidence)) if f == format => confidence,
        Some(Guess::Family(family, confidence)) if family == format.family() => confidence,
        _ => 0,
    }
}

fn guess(header: &[u8]) -> Option<Guess> {
    if !header.starts_with(b"PK\x03\x04") {
        return None;
    }
    let mut family = None;
    for (index, entry) in (LocalEntries { data: header, pos: 0 }).enumerate() {
        if index == 0 && entry.name == b"mimetype" {
            let stored = entry.method == 0;
            let body = if stored { entry.data.to_vec() } else { inflate_prefix(entry.data) };
            let confidence = if stored { EXACT } else { EXACT - 10 };
            if let Some(found) = mimetype_format(&body) {
                return Some(Guess::Exact(found, confidence));
            }
        }
        match entry.name {
            b"[Content_Types].xml" => {
                let body = if entry.method == 0 { entry.data.to_vec() } else { inflate_prefix(entry.data) };
                if let Some(found) = ooxml_main_type(&body) {
                    return Some(Guess::Exact(found, EXACT));
                }
                family = Some(Family::Ooxml);
            }
            b"_rels/.rels" if family.is_none() => family = Some(Family::Ooxml),
            b"META-INF/container.xml" => family = Some(Family::Epub),
            b"META-INF/manifest.xml" if family.is_none() => family = Some(Family::Odf),
            name if name.starts_with(b"word/") => return Some(Guess::Exact(PackageFormat::Docx, BY_PART_NAME)),
            name if name.starts_with(b"ppt/") => return Some(Guess::Exact(PackageFormat::Pptx, BY_PART_NAME)),
            name if name.starts_with(b"xl/") => return Some(Guess::Exact(PackageFormat::Xlsx, BY_PART_NAME)),
            _ => {}
        }
    }
    family.map(|f| Guess::Family(f, BY_FAMILY))
}

fn mimetype_format(body: &[u8]) -> Option<PackageFormat> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if text == "application/epub+zip" {
        return Some(PackageFormat::Epub);
    }
    let kind = text.strip_prefix("application/vnd.oasis.opendocument.")?;
    let base = kind.split('-').next().unwrap_or(kind);
    match base {
        "text" => Some(PackageFormat::Odt),
        "spreadsheet" => Some(PackageFormat::Ods),
        "presentation" => Some(PackageFormat::Odp),
        "graphics" => Some(PackageFormat::Odg),
        _ => None,
    }
}

/// Main part content types (`.main+xml`). Embedded workbooks inside a deck use other types, so
/// only the main-part spelling decides.
fn ooxml_main_type(body: &[u8]) -> Option<PackageFormat> {
    const WORD: &[&[u8]] = &[
        b"wordprocessingml.document.main+xml",
        b"wordprocessingml.template.main+xml",
        b"ms-word.document.macroEnabled.main+xml",
        b"ms-word.template.macroEnabledTemplate.main+xml",
    ];
    const SHEET: &[&[u8]] = &[
        b"spreadsheetml.sheet.main+xml",
        b"spreadsheetml.template.main+xml",
        b"ms-excel.sheet.macroEnabled.main+xml",
        b"ms-excel.template.macroEnabled.main+xml",
        b"ms-excel.sheet.binary.macroEnabled.main",
    ];
    const SLIDES: &[&[u8]] = &[
        b"presentationml.presentation.main+xml",
        b"presentationml.template.main+xml",
        b"presentationml.slideshow.main+xml",
        b"ms-powerpoint.presentation.macroEnabled.main+xml",
        b"ms-powerpoint.slideshow.macroEnabled.main+xml",
        b"ms-powerpoint.template.macroEnabled.main+xml",
    ];
    let any = |needles: &[&[u8]]| needles.iter().any(|n| memfind(body, n).is_some());
    if any(WORD) {
        Some(PackageFormat::Docx)
    } else if any(SLIDES) {
        Some(PackageFormat::Pptx)
    } else if any(SHEET) {
        Some(PackageFormat::Xlsx)
    } else {
        None
    }
}

/// Inflates as much of a raw deflate prefix as is present; a truncated header entry still yields
/// its first bytes.
fn inflate_prefix(data: &[u8]) -> Vec<u8> {
    let mut inflater = flate2::Decompress::new(false);
    let mut out = Vec::with_capacity(8192);
    let _ = inflater.decompress_vec(data, &mut out, flate2::FlushDecompress::Sync);
    out
}

struct LocalEntry<'a> {
    name: &'a [u8],
    method: u16,
    /// The entry's data as far as the header reaches.
    data: &'a [u8],
}

struct LocalEntries<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for LocalEntries<'a> {
    type Item = LocalEntry<'a>;

    fn next(&mut self) -> Option<LocalEntry<'a>> {
        let d = self.data;
        let p = self.pos;
        if d.get(p..p + 4)? != b"PK\x03\x04" {
            return None;
        }
        let u16_at = |o: usize| d.get(p + o..p + o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        let u32_at = |o: usize| d.get(p + o..p + o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let flags = u16_at(6)?;
        let method = u16_at(8)?;
        let compressed = u32_at(18)? as usize;
        let name_len = usize::from(u16_at(26)?);
        let extra_len = usize::from(u16_at(28)?);
        let name_start = p + 30;
        let name = d.get(name_start..name_start + name_len)?;
        let data_start = name_start + name_len + extra_len;
        let has_descriptor = flags & 0x0008 != 0;
        let known_size = !(has_descriptor && compressed == 0) && compressed != 0xFFFF_FFFF;
        let data_end = if known_size { data_start.saturating_add(compressed) } else { d.len() };
        let data = d.get(data_start.min(d.len())..data_end.min(d.len())).unwrap_or(&[]);
        // Without a known size the next header cannot be located.
        self.pos = if known_size { data_end } else { usize::MAX };
        Some(LocalEntry { name, method, data })
    }
}

/// First occurrence of `needle` (SIMD substring search: whole-document scans stay fast).
pub(crate) fn memfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    memchr::memmem::find(haystack, needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(name: &str, method: u16, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"PK\x03\x04");
        v.extend_from_slice(&20u16.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&method.to_le_bytes());
        v.extend_from_slice(&[0; 8]);
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(&(name.len() as u16).to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(name.as_bytes());
        v.extend_from_slice(body);
        v
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn pdf_magic() {
        assert_eq!(pdf(b"%PDF-1.7\n"), 250);
        let mut shifted = vec![b' '; 500];
        shifted.extend_from_slice(b"%PDF-1.4");
        assert_eq!(pdf(&shifted), 230);
        let mut far = vec![b' '; 1100];
        far.extend_from_slice(b"%PDF-1.4");
        assert_eq!(pdf(&far), 0);
        assert_eq!(pdf(b"PK\x03\x04"), 0);
        assert_eq!(pdf(b""), 0);
    }

    #[test]
    fn ooxml_from_content_types() {
        let ct = br#"<Types><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Default Extension="xlsx" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"/></Types>"#;
        let header = local("[Content_Types].xml", 8, &deflate(ct));
        assert_eq!(package(&header, PackageFormat::Docx), EXACT);
        assert_eq!(package(&header, PackageFormat::Xlsx), 0);
        let ct = br#"<Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>"#;
        let header = local("[Content_Types].xml", 0, ct);
        assert_eq!(package(&header, PackageFormat::Pptx), EXACT);
    }

    #[test]
    fn ooxml_from_part_names_and_family() {
        let mut header = local("_rels/.rels", 0, b"<Relationships/>");
        header.extend(local("xl/workbook.xml", 0, b"<workbook/>"));
        assert_eq!(package(&header, PackageFormat::Xlsx), BY_PART_NAME);
        let header = local("_rels/.rels", 0, b"<Relationships/>");
        for f in [PackageFormat::Docx, PackageFormat::Xlsx, PackageFormat::Pptx] {
            assert_eq!(package(&header, f), BY_FAMILY);
        }
        assert_eq!(package(&header, PackageFormat::Epub), 0);
    }

    #[test]
    fn odf_and_epub_mimetype() {
        let header = local("mimetype", 0, b"application/vnd.oasis.opendocument.spreadsheet");
        assert_eq!(package(&header, PackageFormat::Ods), EXACT);
        assert_eq!(package(&header, PackageFormat::Odt), 0);
        let header = local("mimetype", 0, b"application/vnd.oasis.opendocument.text-template");
        assert_eq!(package(&header, PackageFormat::Odt), EXACT);
        let header = local("mimetype", 0, b"application/epub+zip");
        assert_eq!(package(&header, PackageFormat::Epub), EXACT);
        let header = local("mimetype", 8, &deflate(b"application/epub+zip"));
        assert_eq!(package(&header, PackageFormat::Epub), EXACT - 10);
        let header = local("mimetype", 0, b"application/vnd.oasis.opendocument.database");
        assert_eq!(package(&header, PackageFormat::Odt), 0);
    }

    #[test]
    fn hostile_headers_do_not_panic() {
        assert_eq!(package(b"PK\x03\x04", PackageFormat::Docx), 0);
        let mut h = local("mimetype", 0, b"application/epub+zip");
        h.truncate(40);
        assert_eq!(package(&h, PackageFormat::Epub), 0);
        let mut bogus = b"PK\x03\x04".to_vec();
        bogus.extend_from_slice(&[0xFF; 60]);
        assert_eq!(package(&bogus, PackageFormat::Docx), 0);
        for len in 0..200 {
            let h = local("[Content_Types].xml", 8, &deflate(b"spreadsheetml.sheet.main+xml"));
            let _ = package(&h[..len.min(h.len())], PackageFormat::Xlsx);
        }
    }
}
