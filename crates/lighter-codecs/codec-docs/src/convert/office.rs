use std::collections::HashSet;

use lighter_plugin_sdk::{CodecError, ProgressSink};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use super::{MAX_TEXT, PAGE, text_limit};
use crate::package::zipio::{self, Archive};
use crate::util::check_cancel;

const MAX_XML: usize = 32 << 20;

fn invalid(reason: impl std::fmt::Display) -> CodecError {
    CodecError::Corrupt(format!("Invalid document XML ({reason})"))
}

fn attr(e: &BytesStart<'_>, name: &[u8]) -> Result<Option<String>, CodecError> {
    for a in e.attributes() {
        let a = a.map_err(invalid)?;
        if a.key.local_name().as_ref() == name {
            return Ok(Some(a.unescape_value().map_err(invalid)?.into_owned()));
        }
    }
    Ok(None)
}

fn part(archive: &Archive<'_>, index: usize) -> Result<Vec<u8>, CodecError> {
    if archive.entries[index].size > MAX_XML as u64 {
        return Err(CodecError::LimitExceeded("Document XML exceeds 32 MiB".into()));
    }
    archive.read(index)
}

pub(super) fn read(bytes: &[u8], word: bool, sink: &dyn ProgressSink) -> Result<String, CodecError> {
    let archive = Archive::parse(bytes)?;
    let name = if word { "word/document.xml" } else { "content.xml" };
    let index = archive.index_of(name).ok_or_else(|| invalid(format!("missing {name}")))?;
    let mut page_styles = HashSet::new();
    if !word && let Some(styles) = archive.index_of("styles.xml") {
        parse(&part(&archive, styles)?, word, &mut page_styles, sink)?;
    }
    parse(&part(&archive, index)?, word, &mut page_styles, sink)
}

// Walk in document order. Reading just the body avoids injecting style definitions,
// annotations, deleted text, field instructions or linked objects into the output.
fn parse(
    xml: &[u8],
    word: bool,
    page_styles: &mut HashSet<String>,
    sink: &dyn ProgressSink,
) -> Result<String, CodecError> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut text = String::new();
    let mut body = false;
    let mut paragraph = false;
    let mut run = false;
    let mut skip = 0usize;
    let mut depth = 0usize;
    let mut style = None;
    let mut first = true;
    let mut next_check = 0;
    loop {
        if text.len() > MAX_TEXT {
            return Err(text_limit());
        }
        if reader.buffer_position() >= next_check {
            check_cancel(sink)?;
            next_check = reader.buffer_position() + 32768;
        }
        let content = paragraph && (!word || run) && skip == 0;
        match reader.read_event().map_err(invalid)? {
            Event::Start(e) => {
                depth += 1;
                if depth > 256 {
                    return Err(invalid("nested too deeply"));
                }
                let name = e.local_name();
                let key = name.as_ref();
                if skip != 0
                    || matches!(
                        key,
                        b"del"
                            | b"annotation"
                            | b"tracked-changes"
                            | b"moveFrom"
                            | b"drawing"
                            | b"tabs"
                            | b"pPrChange"
                            | b"rPrChange"
                    )
                {
                    skip += 1;
                    continue;
                }
                match key {
                    b"style" if !word => style = attr(&e, b"name")?,
                    b"paragraph-properties" if !word && attr(&e, b"break-before")?.as_deref() == Some("page") => {
                        if let Some(name) = style.take() {
                            page_styles.insert(name);
                        }
                    }
                    b"body" if word => body = true,
                    b"text" if !word => body = true,
                    b"p" | b"h" if body => {
                        let page = !word && attr(&e, b"style-name")?.is_some_and(|s| page_styles.contains(&s));
                        if page {
                            text.push(PAGE);
                        } else if !first {
                            text.push('\n');
                        }
                        first = false;
                        paragraph = true;
                    }
                    b"t" if word => run = true,
                    b"tab" if paragraph => text.push('\t'),
                    b"cr" if paragraph && word => text.push('\n'),
                    b"br" if paragraph && word => {
                        text.push(if attr(&e, b"type")?.as_deref() == Some("page") { PAGE } else { '\n' });
                    }
                    b"pageBreakBefore"
                        if paragraph
                            && word
                            && !matches!(attr(&e, b"val")?.as_deref(), Some("false" | "0" | "off")) =>
                    {
                        if text.ends_with('\n') {
                            text.pop();
                        }
                        if !text.is_empty() {
                            text.push(PAGE);
                        }
                    }
                    b"line-break" if paragraph && !word => text.push('\n'),
                    b"soft-page-break" if paragraph && !word => text.push(PAGE),
                    b"s" if paragraph && !word => {
                        let count =
                            attr(&e, b"c")?.map(|n| n.parse::<usize>()).transpose().map_err(invalid)?.unwrap_or(1);
                        if count > MAX_TEXT.saturating_sub(text.len()) {
                            return Err(text_limit());
                        }
                        text.extend(std::iter::repeat_n(' ', count));
                    }
                    _ => {}
                }
            }
            Event::End(e) => {
                depth = depth.checked_sub(1).ok_or_else(|| invalid("end tag"))?;
                if skip != 0 {
                    skip -= 1;
                    continue;
                }
                match e.local_name().as_ref() {
                    b"body" if word => body = false,
                    b"text" if !word => body = false,
                    b"p" | b"h" => paragraph = false,
                    b"t" => run = false,
                    b"style" => style = None,
                    _ => {}
                }
            }
            Event::Text(e) if content => text.push_str(&e.xml_content().map_err(invalid)?),
            Event::CData(e) if content => text.push_str(&e.xml_content().map_err(invalid)?),
            Event::GeneralRef(e) if content => {
                if let Some(c) = e.resolve_char_ref().map_err(invalid)? {
                    text.push(c);
                } else {
                    let name = e.decode().map_err(invalid)?;
                    text.push_str(
                        quick_xml::escape::resolve_xml_entity(&name).ok_or_else(|| invalid("unknown reference"))?,
                    );
                }
            }
            Event::DocType(_) => return Err(invalid("DOCTYPE is not supported")),
            Event::Eof if depth != 0 => return Err(invalid("truncated document")),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(text)
}

const TYPES: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
const RELS: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
const MANIFEST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">
<manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/>
<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>
</manifest:manifest>"#;
const WORD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t xml:space="preserve">"#;
const ODT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content office:version="1.3" xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
 xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
 xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
<office:automatic-styles><style:style style:name="PageStart" style:family="paragraph"><style:paragraph-properties fo:break-before="page"/></style:style></office:automatic-styles>
<office:body><office:text><text:p>"#;

pub(super) fn write(text: &str, word: bool, sink: &dyn ProgressSink) -> Result<Vec<u8>, CodecError> {
    let mut xml = String::from(if word { WORD } else { ODT });
    let mut chars = text.chars().peekable();
    let mut next_check = 0;
    while let Some(c) = chars.next() {
        if xml.len() >= next_check {
            check_cancel(sink)?;
            if xml.len() > MAX_XML - 65536 {
                return Err(CodecError::LimitExceeded("Converted document markup exceeds 32 MiB".into()));
            }
            next_check = xml.len() + 32768;
        }
        match c {
            '&' => xml.push_str("&amp;"),
            '<' => xml.push_str("&lt;"),
            '>' => xml.push_str("&gt;"),
            '\n' if word => xml.push_str(r#"</w:t></w:r></w:p><w:p><w:r><w:t xml:space="preserve">"#),
            '\t' if word => xml.push_str(r#"</w:t><w:tab/><w:t xml:space="preserve">"#),
            PAGE if word => xml.push_str(r#"</w:t><w:br w:type="page"/><w:t xml:space="preserve">"#),
            '\n' => xml.push_str("</text:p><text:p>"),
            '\t' => xml.push_str("<text:tab/>"),
            PAGE => xml.push_str(r#"</text:p><text:p text:style-name="PageStart">"#),
            ' ' if !word => {
                let mut n = 1;
                while chars.next_if_eq(&' ').is_some() {
                    n += 1;
                }
                if n == 1 {
                    xml.push_str("<text:s/>");
                } else {
                    xml.push_str(&format!(r#"<text:s text:c="{n}"/>"#));
                }
            }
            _ => xml.push(c),
        }
    }
    let data = if word {
        xml.push_str("</w:t></w:r></w:p><w:sectPr/></w:body></w:document>");
        zipio::build(
            &[
                ("[Content_Types].xml", TYPES, true),
                ("_rels/.rels", RELS, true),
                ("word/document.xml", xml.as_bytes(), true),
            ],
            &[],
        )
    } else {
        xml.push_str("</text:p></office:text></office:body></office:document-content>");
        zipio::build(
            &[
                ("mimetype", b"application/vnd.oasis.opendocument.text", false),
                ("content.xml", xml.as_bytes(), true),
                ("META-INF/manifest.xml", MANIFEST, true),
            ],
            &[],
        )
    };
    Ok(data)
}
