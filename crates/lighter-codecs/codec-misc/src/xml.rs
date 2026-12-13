//! Safe XML minification. Only markup-level redundancy goes: whitespace-only text between
//! elements of element-only content, whitespace inside tags, and (Balanced/Aggressive) comments,
//! processing instructions other than stylesheet/model/Office/XMP ones, `<a></a>` → `<a/>` and
//! `&quot;`-heavy attribute quoting. Text, CDATA, entity references, the XML declaration and the
//! DOCTYPE are copied byte for byte; entities are never expanded.
//!
//! Whitespace is kept under `xml:space="preserve"`, in mixed content (judged per element name
//! across the whole document and from `<!ELEMENT … (#PCDATA` declarations) and inside XHTML,
//! DocBook and TEI subtrees, where it is text.

use std::collections::HashSet;

use lighter_plugin_sdk::common::Intensity;
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig, groups,
};
use memchr::{memchr, memmem};

use crate::common::{Digest, MIB, already_optimal, check_cancelled, corrupt, note_target, read_input, skip_bom_ws};

const MAX_XML: u64 = 512 * MIB;

/// Namespaces of document vocabularies whose whitespace is text.
const DOCUMENT_NAMESPACES: &[&[u8]] =
    &[b"http://www.w3.org/1999/xhtml", b"http://docbook.org/ns/docbook", b"http://www.tei-c.org/ns/1.0"];

/// Namespaces of formats other codecs own (SVG, OOXML parts, ODF).
const FOREIGN_NAMESPACES: &[&[u8]] = &[
    b"http://www.w3.org/2000/svg",
    b"http://www.w3.org/1999/xhtml",
    b"http://schemas.openxmlformats.org/",
    b"http://schemas.microsoft.com/office/",
    b"urn:oasis:names:tc:opendocument:",
];

/// Encodings in which ASCII bytes do not always mean ASCII characters.
const UNSAFE_ENCODINGS: &[&str] = &[
    "utf-16",
    "utf-32",
    "ucs-2",
    "ucs-4",
    "utf-7",
    "shift_jis",
    "sjis",
    "cp932",
    "windows-31j",
    "gbk",
    "gb18030",
    "big5",
    "iso-2022",
    "ebcdic",
    "ibm",
    "cp037",
    "cp500",
];

/// XML documents and XML-based data formats.
#[derive(Debug, Default)]
pub struct XmlCodec;

impl CodecPlugin for XmlCodec {
    fn id(&self) -> &'static str {
        "xml"
    }

    fn group_id(&self) -> &'static str {
        groups::MISC
    }

    fn display_name(&self) -> &'static str {
        "XML"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &[
            "xml", "rss", "atom", "kml", "gpx", "plist", "xsd", "xsl", "xslt", "wsdl", "resx", "xaml", "dae", "x3d",
            "musicxml", "xlf", "xliff", "csproj", "vbproj", "vcxproj", "props", "targets", "nuspec",
        ]
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        sniff(header)
    }

    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }

    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        compress(input, config, sink)
    }
}

#[derive(Debug, Clone, Copy)]
struct XmlError {
    at: usize,
    message: &'static str,
}

fn err<T>(at: usize, message: &'static str) -> Result<T, XmlError> {
    Err(XmlError { at, message })
}

fn located(src: &[u8], error: XmlError) -> CodecError {
    let at = error.at.min(src.len());
    let line = memchr::memchr_iter(b'\n', &src[..at]).count() + 1;
    let column = at - src[..at].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1) + 1;
    corrupt(format!("invalid XML at line {line}, column {column}: {}", error.message))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok<'a> {
    Decl(&'a [u8]),
    Doctype(&'a [u8]),
    Comment(&'a [u8]),
    Pi {
        raw: &'a [u8],
        target: &'a [u8],
    },
    /// `attrs` is the validated region between the name and `>`/`/>`.
    Start {
        name: &'a [u8],
        attrs: &'a [u8],
        empty: bool,
    },
    End {
        name: &'a [u8],
    },
    Text(&'a [u8]),
    CData(&'a [u8]),
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn all_ws(text: &[u8]) -> bool {
    text.iter().all(|&b| is_ws(b))
}

fn name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b':' || b >= 0x80
}

fn name_char(b: u8) -> bool {
    name_start(b) || b.is_ascii_digit() || b == b'-' || b == b'.'
}

/// A well-formedness-checking XML tokenizer over a complete document.
struct Tokenizer<'a> {
    src: &'a [u8],
    pos: usize,
    stack: Vec<&'a [u8]>,
    root_done: bool,
    root_seen: bool,
    doctype_seen: bool,
}

impl<'a> Tokenizer<'a> {
    fn new(src: &'a [u8]) -> Self {
        Self { src, pos: 0, stack: Vec::new(), root_done: false, root_seen: false, doctype_seen: false }
    }

    fn name(&self, at: usize) -> Result<usize, XmlError> {
        if !self.src.get(at).copied().is_some_and(name_start) {
            return err(at, "expected a name");
        }
        let mut end = at + 1;
        while self.src.get(end).copied().is_some_and(name_char) {
            end += 1;
        }
        Ok(end)
    }

    fn find(&self, from: usize, needle: &[u8], what: &'static str) -> Result<usize, XmlError> {
        match memmem::find(&self.src[from..], needle) {
            Some(i) => Ok(from + i),
            None => err(from, what),
        }
    }

    fn next(&mut self) -> Result<Option<Tok<'a>>, XmlError> {
        let src = self.src;
        let start = self.pos;
        if start >= src.len() {
            if !self.stack.is_empty() {
                return err(start, "document ends inside an element");
            }
            if !self.root_seen {
                return err(start, "no root element");
            }
            return Ok(None);
        }
        if src[start] != b'<' {
            let end = memchr(b'<', &src[start..]).map_or(src.len(), |i| start + i);
            let text = &src[start..end];
            if self.stack.is_empty() {
                if !all_ws(text) {
                    return err(start, "text outside the root element");
                }
            } else {
                check_text(text, start)?;
            }
            self.pos = end;
            return Ok(Some(Tok::Text(text)));
        }
        let rest = &src[start..];
        if rest.starts_with(b"<?") {
            let end = self.find(start + 2, b"?>", "unterminated processing instruction")? + 2;
            let target_end = self.name(start + 2)?;
            let target = &src[start + 2..target_end];
            if !src.get(target_end).copied().is_some_and(|b| is_ws(b) || b == b'?') {
                return err(target_end, "invalid processing instruction target");
            }
            self.pos = end;
            if target.eq_ignore_ascii_case(b"xml") {
                if start != 0 {
                    return err(start, "XML declaration must come first");
                }
                return Ok(Some(Tok::Decl(&src[start..end])));
            }
            return Ok(Some(Tok::Pi { raw: &src[start..end], target }));
        }
        if rest.starts_with(b"<!--") {
            let end = self.find(start + 4, b"-->", "unterminated comment")?;
            if memmem::find(&src[start + 4..end], b"--").is_some() || (end > start + 4 && src[end - 1] == b'-') {
                return err(start, "\"--\" is not allowed inside a comment");
            }
            self.pos = end + 3;
            return Ok(Some(Tok::Comment(&src[start..end + 3])));
        }
        if rest.starts_with(b"<![CDATA[") {
            if self.stack.is_empty() {
                return err(start, "CDATA outside the root element");
            }
            let end = self.find(start + 9, b"]]>", "unterminated CDATA section")? + 3;
            self.pos = end;
            return Ok(Some(Tok::CData(&src[start..end])));
        }
        if rest.starts_with(b"<!DOCTYPE") {
            if self.root_seen || self.doctype_seen {
                return err(start, "DOCTYPE must come once, before the root element");
            }
            self.doctype_seen = true;
            let end = doctype_end(src, start)?;
            self.pos = end;
            return Ok(Some(Tok::Doctype(&src[start..end])));
        }
        if rest.starts_with(b"</") {
            let name_end = self.name(start + 2)?;
            let name = &src[start + 2..name_end];
            let mut i = name_end;
            while src.get(i).copied().is_some_and(is_ws) {
                i += 1;
            }
            if src.get(i) != Some(&b'>') {
                return err(i, "expected '>' to end the closing tag");
            }
            match self.stack.pop() {
                Some(open) if open == name => {}
                Some(_) => return err(start, "closing tag does not match the open element"),
                None => return err(start, "closing tag without an open element"),
            }
            if self.stack.is_empty() {
                self.root_done = true;
            }
            self.pos = i + 1;
            return Ok(Some(Tok::End { name }));
        }
        if rest.starts_with(b"<!") {
            return err(start, "unexpected markup declaration");
        }
        let name_end = self.name(start + 1)?;
        let name = &src[start + 1..name_end];
        if self.root_done {
            return err(start, "more than one root element");
        }
        let (attrs_end, empty, end) = scan_attributes(src, name_end)?;
        self.root_seen = true;
        if empty {
            if self.stack.is_empty() {
                self.root_done = true;
            }
        } else {
            self.stack.push(name);
        }
        self.pos = end;
        Ok(Some(Tok::Start { name, attrs: &src[name_end..attrs_end], empty }))
    }
}

/// Validates character and entity references and the `]]>` rule in character data.
fn check_text(text: &[u8], offset: usize) -> Result<(), XmlError> {
    if let Some(i) = memmem::find(text, b"]]>") {
        return err(offset + i, "\"]]>\" is not allowed in text");
    }
    check_references(text, offset)
}

fn check_references(text: &[u8], offset: usize) -> Result<(), XmlError> {
    let mut from = 0;
    while let Some(i) = memchr(b'&', &text[from..]) {
        let at = from + i;
        let semi = memchr(b';', &text[at..])
            .map(|j| at + j)
            .ok_or(XmlError { at: offset + at, message: "'&' must start an entity or character reference" })?;
        let body = &text[at + 1..semi];
        let ok = match body {
            [b'#', b'x', hex @ ..] => !hex.is_empty() && hex.iter().all(u8::is_ascii_hexdigit),
            [b'#', dec @ ..] => !dec.is_empty() && dec.iter().all(u8::is_ascii_digit),
            [first, rest @ ..] => name_start(*first) && rest.iter().all(|&b| name_char(b)),
            [] => false,
        };
        if !ok {
            return err(offset + at, "'&' must start an entity or character reference");
        }
        from = semi + 1;
    }
    Ok(())
}

/// Returns (end of the attribute region, self-closing, end of the tag).
fn scan_attributes(src: &[u8], mut i: usize) -> Result<(usize, bool, usize), XmlError> {
    let mut names: Vec<&[u8]> = Vec::new();
    let mut seen: Option<HashSet<&[u8]>> = None;
    loop {
        let ws_start = i;
        while src.get(i).copied().is_some_and(is_ws) {
            i += 1;
        }
        match src.get(i) {
            Some(b'>') => return Ok((ws_start, false, i + 1)),
            Some(b'/') if src.get(i + 1) == Some(&b'>') => return Ok((ws_start, true, i + 2)),
            None => return err(i, "unterminated start tag"),
            _ => {}
        }
        if i == ws_start {
            return err(i, "attributes must be separated by whitespace");
        }
        let name_start_at = i;
        if !src.get(i).copied().is_some_and(name_start) {
            return err(i, "expected an attribute name");
        }
        while src.get(i).copied().is_some_and(name_char) {
            i += 1;
        }
        let name = &src[name_start_at..i];
        let duplicate = match &mut seen {
            Some(set) => !set.insert(name),
            None => {
                let dup = names.contains(&name);
                names.push(name);
                if names.len() > 16 {
                    seen = Some(names.drain(..).collect());
                }
                dup
            }
        };
        if duplicate {
            return err(name_start_at, "duplicate attribute");
        }
        while src.get(i).copied().is_some_and(is_ws) {
            i += 1;
        }
        if src.get(i) != Some(&b'=') {
            return err(i, "expected '=' after the attribute name");
        }
        i += 1;
        while src.get(i).copied().is_some_and(is_ws) {
            i += 1;
        }
        let quote = match src.get(i) {
            Some(&q @ (b'"' | b'\'')) => q,
            _ => return err(i, "attribute value must be quoted"),
        };
        let value_start = i + 1;
        let value_end = memchr(quote, &src[value_start..])
            .map(|j| value_start + j)
            .ok_or(XmlError { at: i, message: "unterminated attribute value" })?;
        let value = &src[value_start..value_end];
        if let Some(j) = memchr(b'<', value) {
            return err(value_start + j, "'<' is not allowed in an attribute value");
        }
        check_references(value, value_start)?;
        i = value_end + 1;
    }
}

/// Attributes of a validated region: (name, quote, raw value).
fn attributes(mut region: &[u8]) -> impl Iterator<Item = (&[u8], u8, &[u8])> {
    std::iter::from_fn(move || {
        let start = region.iter().position(|&b| !is_ws(b))?;
        region = &region[start..];
        let name_end = region.iter().position(|&b| !name_char(b))?;
        let name = &region[..name_end];
        let eq = memchr(b'=', region)?;
        let open = region[eq + 1..].iter().position(|&b| b == b'"' || b == b'\'')? + eq + 1;
        let quote = region[open];
        let close = memchr(quote, &region[open + 1..])? + open + 1;
        let value = &region[open + 1..close];
        region = &region[close + 1..];
        Some((name, quote, value))
    })
}

/// End of `<!DOCTYPE …>`, honouring quoted literals, comments and PIs in the internal subset.
fn doctype_end(src: &[u8], start: usize) -> Result<usize, XmlError> {
    let mut i = start + 9;
    let mut in_subset = false;
    while i < src.len() {
        match src[i] {
            q @ (b'"' | b'\'') => {
                i = memchr(q, &src[i + 1..])
                    .map(|j| i + 1 + j)
                    .ok_or(XmlError { at: i, message: "unterminated literal in DOCTYPE" })?;
            }
            b'[' if !in_subset => in_subset = true,
            b']' if in_subset => in_subset = false,
            b'<' if in_subset && src[i..].starts_with(b"<!--") => {
                i = memmem::find(&src[i + 4..], b"-->")
                    .map(|j| i + 4 + j + 2)
                    .ok_or(XmlError { at: i, message: "unterminated comment in DOCTYPE" })?;
            }
            b'<' if in_subset && src[i..].starts_with(b"<?") => {
                i = memmem::find(&src[i + 2..], b"?>")
                    .map(|j| i + 2 + j + 1)
                    .ok_or(XmlError { at: i, message: "unterminated processing instruction in DOCTYPE" })?;
            }
            b'>' if !in_subset => return Ok(i + 1),
            _ => {}
        }
        i += 1;
    }
    err(start, "unterminated DOCTYPE")
}

/// Element names the internal DTD subset declares as mixed (`(#PCDATA…` or `ANY`) or with an
/// `xml:space` default of `preserve`.
fn dtd_hints(doctype: &[u8]) -> (HashSet<Vec<u8>>, HashSet<Vec<u8>>) {
    let mut mixed = HashSet::new();
    let mut preserve = HashSet::new();
    let declaration_name = |decl: &[u8]| -> Option<(Vec<u8>, usize)> {
        let start = decl.iter().position(|&b| !is_ws(b))?;
        let len = decl[start..].iter().position(|&b| !name_char(b)).unwrap_or(decl.len() - start);
        (len > 0).then(|| (decl[start..start + len].to_vec(), start + len))
    };
    for (needle, mixed_kind) in [(&b"<!ELEMENT"[..], true), (b"<!ATTLIST", false)] {
        for at in memmem::find_iter(doctype, needle) {
            let decl = &doctype[at + needle.len()..];
            let decl = &decl[..memchr(b'>', decl).unwrap_or(decl.len())];
            let Some((name, after)) = declaration_name(decl) else { continue };
            let body: Vec<u8> = decl[after..].iter().copied().filter(|b| !is_ws(*b)).collect();
            if mixed_kind {
                if body.starts_with(b"(#PCDATA") || body.starts_with(b"ANY") {
                    mixed.insert(name);
                }
            } else if let Some(space) = memmem::find(&body, b"xml:space")
                && memmem::find(&body[space..], b"preserve").is_some()
            {
                preserve.insert(name);
            }
        }
    }
    (mixed, preserve)
}

/// Facts from the first pass.
struct Plan<'a> {
    /// Per element, in document order: it has child elements.
    has_children: Vec<bool>,
    mixed: HashSet<&'a [u8]>,
    dtd_mixed: HashSet<Vec<u8>>,
    dtd_preserve: HashSet<Vec<u8>>,
}

fn plan(src: &[u8]) -> Result<Plan<'_>, XmlError> {
    let mut tokens = Tokenizer::new(src);
    let mut has_children = Vec::new();
    let mut mixed = HashSet::new();
    let (mut dtd_mixed, mut dtd_preserve) = (HashSet::new(), HashSet::new());
    // (ordinal, has text, has children)
    let mut stack: Vec<(usize, bool, bool)> = Vec::new();
    while let Some(token) = tokens.next()? {
        match token {
            Tok::Doctype(raw) => (dtd_mixed, dtd_preserve) = dtd_hints(raw),
            Tok::Start { empty, .. } => {
                if let Some(parent) = stack.last_mut() {
                    parent.2 = true;
                }
                has_children.push(false);
                if !empty {
                    stack.push((has_children.len() - 1, false, false));
                }
            }
            Tok::End { name } => {
                if let Some((ordinal, text, children)) = stack.pop() {
                    has_children[ordinal] = children;
                    if text && children {
                        mixed.insert(name);
                    }
                }
            }
            Tok::Text(text) if !all_ws(text) => {
                if let Some(top) = stack.last_mut() {
                    top.1 = true;
                }
            }
            Tok::CData(_) => {
                if let Some(top) = stack.last_mut() {
                    top.1 = true;
                }
            }
            _ => {}
        }
    }
    Ok(Plan { has_children, mixed, dtd_mixed, dtd_preserve })
}

/// What a pass removes.
#[derive(Debug, Clone, Copy)]
struct Mode {
    whitespace: bool,
    comments: bool,
    pis: bool,
    collapse: bool,
    requote: bool,
}

impl Mode {
    fn for_intensity(intensity: Intensity) -> Self {
        let full = intensity != Intensity::Lossless;
        Self { whitespace: true, comments: full, pis: full, collapse: full, requote: full }
    }

    const KEEP_ALL: Mode = Mode { whitespace: false, comments: false, pis: false, collapse: false, requote: false };
}

fn keep_pi(target: &[u8]) -> bool {
    let target = target.to_ascii_lowercase();
    target.starts_with(b"xml") || target.starts_with(b"mso-") || target == b"xpacket" || target == b"php"
}

#[derive(Clone, Copy)]
struct Frame {
    removable_ws: bool,
    preserve: bool,
    document: bool,
}

/// Walks the document, telling `visit` which tokens survive under `mode`.
fn walk<'a>(
    src: &'a [u8],
    plan: &Plan<'a>,
    mode: Mode,
    mut visit: impl FnMut(Tok<'a>, Option<Frame>) -> Result<(), XmlError>,
) -> Result<(), XmlError> {
    let mut tokens = Tokenizer::new(src);
    let mut stack: Vec<Frame> = Vec::new();
    let mut ordinal = 0usize;
    while let Some(token) = tokens.next()? {
        match token {
            Tok::Comment(_) if mode.comments => {}
            Tok::Pi { target, .. } if mode.pis && !keep_pi(target) => {}
            Tok::Text(text) if stack.is_empty() => {
                // Whitespace around the root is not content; non-whitespace was rejected.
                if !mode.whitespace {
                    visit(Tok::Text(text), None)?;
                }
            }
            Tok::Text(text) if mode.whitespace && all_ws(text) && stack.last().is_some_and(|f| f.removable_ws) => {}
            Tok::Start { name, attrs, empty } => {
                let parent = stack.last().copied();
                let mut preserve = parent.is_some_and(|p| p.preserve) || plan.dtd_preserve.contains(name);
                let mut document = parent.is_some_and(|p| p.document) || (parent.is_none() && name == b"html");
                for (attr, _, value) in attributes(attrs) {
                    if attr == b"xml:space" {
                        preserve = value == b"preserve";
                    } else if attr == b"xmlns" && DOCUMENT_NAMESPACES.contains(&value) {
                        document = true;
                    }
                }
                let children = plan.has_children.get(ordinal).copied().unwrap_or(false);
                ordinal += 1;
                let frame = Frame {
                    removable_ws: children
                        && !preserve
                        && !document
                        && !plan.mixed.contains(name)
                        && !plan.dtd_mixed.contains(name),
                    preserve,
                    document,
                };
                visit(token, Some(frame))?;
                if !empty {
                    stack.push(frame);
                }
            }
            Tok::End { .. } => {
                stack.pop();
                visit(token, None)?;
            }
            other => visit(other, stack.last().copied())?,
        }
    }
    Ok(())
}

/// Writes one attribute, switching quotes when that removes `&quot;`/`&apos;` references.
fn write_attribute(out: &mut Vec<u8>, name: &[u8], quote: u8, value: &[u8], requote: bool) {
    out.push(b' ');
    out.extend_from_slice(name);
    out.push(b'=');
    let (entity, other, literal): (&[u8], u8, u8) =
        if quote == b'"' { (b"&quot;", b'\'', b'"') } else { (b"&apos;", b'"', b'\'') };
    if requote && memmem::find(value, entity).is_some() && memchr(other, value).is_none() {
        out.push(other);
        let mut rest = value;
        while let Some(i) = memmem::find(rest, entity) {
            out.extend_from_slice(&rest[..i]);
            out.push(literal);
            rest = &rest[i + entity.len()..];
        }
        out.extend_from_slice(rest);
        out.push(other);
        return;
    }
    out.push(quote);
    out.extend_from_slice(value);
    out.push(quote);
}

fn emit<'a>(src: &'a [u8], plan: &Plan<'a>, mode: Mode, out: &mut Vec<u8>) -> Result<(), XmlError> {
    let mut open_pending = false;
    walk(src, plan, mode, |token, _| {
        let flush = |out: &mut Vec<u8>, pending: &mut bool| {
            if *pending {
                out.push(b'>');
                *pending = false;
            }
        };
        match token {
            Tok::Start { name, attrs, empty } => {
                flush(out, &mut open_pending);
                out.push(b'<');
                out.extend_from_slice(name);
                for (attr, quote, value) in attributes(attrs) {
                    write_attribute(out, attr, quote, value, mode.requote);
                }
                if empty {
                    out.extend_from_slice(b"/>");
                } else if mode.collapse {
                    open_pending = true;
                } else {
                    out.push(b'>');
                }
            }
            Tok::End { name } => {
                if open_pending {
                    out.extend_from_slice(b"/>");
                    open_pending = false;
                } else {
                    out.extend_from_slice(b"</");
                    out.extend_from_slice(name);
                    out.push(b'>');
                }
            }
            Tok::Decl(raw)
            | Tok::Doctype(raw)
            | Tok::Comment(raw)
            | Tok::Pi { raw, .. }
            | Tok::Text(raw)
            | Tok::CData(raw) => {
                flush(out, &mut open_pending);
                out.extend_from_slice(raw);
            }
        }
        Ok(())
    })
}

/// Digest of the document's infoset as far as minification may touch it: adjacent text is
/// merged, attribute quoting is decoded, `<a/>` equals `<a></a>`.
fn canonical<'a>(src: &'a [u8], plan: &Plan<'a>, mode: Mode) -> Result<(u128, u64), XmlError> {
    let mut digest = Digest::default();
    let mut text: Vec<u8> = Vec::new();
    let event = |digest: &mut Digest, text: &mut Vec<u8>, kind: u8, parts: &[&[u8]]| {
        if !text.is_empty() {
            digest.update(b"T");
            digest.update(&(text.len() as u64).to_le_bytes());
            digest.update(text);
            text.clear();
        }
        if kind != 0 {
            digest.update(&[kind]);
            for part in parts {
                digest.update(&(part.len() as u64).to_le_bytes());
                digest.update(part);
            }
        }
    };
    walk(src, plan, mode, |token, _| {
        match token {
            Tok::Text(raw) => text.extend_from_slice(raw),
            Tok::Start { name, attrs, empty } => {
                let mut parts: Vec<Vec<u8>> = vec![name.to_vec()];
                for (attr, quote, value) in attributes(attrs) {
                    let entity: &[u8] = if quote == b'"' { b"&quot;" } else { b"&apos;" };
                    let literal: &[u8] = if quote == b'"' { b"\"" } else { b"'" };
                    let mut decoded = Vec::with_capacity(value.len());
                    let mut rest = value;
                    while let Some(i) = memmem::find(rest, entity) {
                        decoded.extend_from_slice(&rest[..i]);
                        decoded.extend_from_slice(literal);
                        rest = &rest[i + entity.len()..];
                    }
                    decoded.extend_from_slice(rest);
                    // Switching quote style re-encodes the other quote character the same way.
                    let mut normalized = Vec::with_capacity(decoded.len());
                    let mut rest = &decoded[..];
                    while let Some(i) = memmem::find(rest, if quote == b'"' { b"&apos;" } else { b"&quot;" }) {
                        normalized.extend_from_slice(&rest[..i]);
                        normalized.extend_from_slice(if quote == b'"' { b"'" } else { b"\"" });
                        rest = &rest[i + 6..];
                    }
                    normalized.extend_from_slice(rest);
                    parts.push(attr.to_vec());
                    parts.push(normalized);
                }
                let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
                event(&mut digest, &mut text, b'S', &refs);
                if empty {
                    event(&mut digest, &mut text, b'E', &[name]);
                }
            }
            Tok::End { name } => event(&mut digest, &mut text, b'E', &[name]),
            Tok::Decl(raw) => event(&mut digest, &mut text, b'D', &[raw]),
            Tok::Doctype(raw) => event(&mut digest, &mut text, b'Y', &[raw]),
            Tok::Comment(raw) => event(&mut digest, &mut text, b'C', &[raw]),
            Tok::Pi { raw, .. } => event(&mut digest, &mut text, b'P', &[raw]),
            Tok::CData(raw) => event(&mut digest, &mut text, b'A', &[raw]),
        }
        Ok(())
    })?;
    event(&mut digest, &mut text, 0, &[]);
    Ok(digest.finish())
}

/// The declared encoding, if any.
fn declared_encoding(body: &[u8]) -> Option<String> {
    if !body.starts_with(b"<?xml") {
        return None;
    }
    let end = memmem::find(body, b"?>")?;
    let decl = &body[..end];
    let at = memmem::find(decl, b"encoding")?;
    let rest = &decl[at + 8..];
    let open = rest.iter().position(|&b| b == b'"' || b == b'\'')?;
    let quote = rest[open];
    let close = memchr(quote, &rest[open + 1..])? + open + 1;
    Some(String::from_utf8_lossy(&rest[open + 1..close]).to_ascii_lowercase())
}

fn unsafe_encoding(encoding: &str) -> bool {
    UNSAFE_ENCODINGS.iter().any(|e| encoding.starts_with(e))
}

fn sniff(header: &[u8]) -> u8 {
    if header.starts_with(&[0xFE, 0xFF]) || header.starts_with(&[0xFF, 0xFE]) || header.starts_with(&[0, 0]) {
        return 0;
    }
    let body = &header[skip_bom_ws(header)..];
    let decl = body.starts_with(b"<?xml");
    if !(decl
        || body.starts_with(b"<!")
        || (body.first() == Some(&b'<') && body.get(1).copied().is_some_and(name_start)))
    {
        return 0;
    }
    if declared_encoding(body).is_some_and(|e| unsafe_encoding(&e))
        || memmem::find(header, b"<?mso-application").is_some()
    {
        return 0;
    }
    let mut tokens = Tokenizer::new(body);
    loop {
        match tokens.next() {
            Ok(Some(Tok::Start { name, attrs, .. })) => {
                let local = name.rsplit(|&b| b == b':').next().unwrap_or(name);
                if local == b"svg" || local == b"html" {
                    return 0;
                }
                let foreign = attributes(attrs).any(|(attr, _, value)| {
                    (attr == b"xmlns" || attr.starts_with(b"xmlns:"))
                        && FOREIGN_NAMESPACES.iter().any(|ns| value.starts_with(ns))
                });
                if foreign {
                    return 0;
                }
                return if decl { 100 } else { 80 };
            }
            Ok(Some(Tok::Text(_) | Tok::Decl(_) | Tok::Comment(_) | Tok::Pi { .. } | Tok::Doctype(_))) => {}
            // The root lies beyond the header (a long DOCTYPE): the declaration is evidence enough.
            Ok(_) | Err(_) => return if decl { 70 } else { 0 },
        }
    }
}

fn compress(input: &InputSource, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    let data = read_input(input, MAX_XML, "XML document")?;
    let bom = if data.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    let src = &data[bom..];
    if data.starts_with(&[0xFE, 0xFF]) || data.starts_with(&[0xFF, 0xFE]) || data.starts_with(&[0, 0]) {
        return Err(CodecError::Unsupported("UTF-16/UTF-32 XML is not minified; save it as UTF-8".into()));
    }
    let encoding = declared_encoding(src);
    if let Some(e) = encoding.as_deref().filter(|e| unsafe_encoding(e)) {
        return Err(CodecError::Unsupported(format!("XML in {e} is not minified; save it as UTF-8")));
    }
    if encoding.as_deref().is_none_or(|e| e == "utf-8" || e == "utf8")
        && let Err(e) = std::str::from_utf8(src)
    {
        return Err(located(src, XmlError { at: e.valid_up_to(), message: "invalid UTF-8" }));
    }
    if let Some(at) = src.iter().position(|&b| b < 0x20 && !is_ws(b)) {
        return Err(located(src, XmlError { at, message: "control characters are not allowed in XML" }));
    }
    sink.progress(10);
    let plan = plan(src).map_err(|e| located(src, e))?;
    check_cancelled(sink)?;
    sink.progress(40);
    let mode = Mode::for_intensity(config.intensity());
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..bom]);
    emit(src, &plan, mode, &mut out).map_err(|e| located(src, e))?;
    if out.len() >= data.len() {
        return Err(already_optimal("XML is already minified"));
    }
    check_cancelled(sink)?;
    sink.progress(70);

    let expected = canonical(src, &plan, mode).map_err(|e| located(src, e))?;
    let result = &out[bom..];
    let result_plan = Plan {
        has_children: Vec::new(),
        mixed: HashSet::new(),
        dtd_mixed: HashSet::new(),
        dtd_preserve: HashSet::new(),
    };
    let actual = canonical(result, &result_plan, Mode::KEEP_ALL)
        .map_err(|e| CodecError::Other(format!("minified XML failed verification: {}", located(result, e))))?;
    if actual != expected {
        return Err(CodecError::Other("minified XML failed verification: content differs".into()));
    }
    sink.progress(100);
    let len = out.len() as u64;
    Ok(note_target(OutputMeta::bytes(out, input.extension()), config, len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::{NullSink, OutputData, ParamValue};

    fn minify(src: &str, intensity: u16) -> Result<String, CodecError> {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("doc.xml", src.as_bytes().to_vec(), dir.path());
        let config = ResolvedConfig::new().with("intensity", ParamValue::Enum(intensity));
        let out = XmlCodec.compress(&input, &config, &NullSink)?;
        match out.data {
            OutputData::Bytes(b) => Ok(String::from_utf8(b).unwrap()),
            OutputData::File(p) => Ok(std::fs::read_to_string(p).unwrap()),
        }
    }

    #[test]
    fn element_only_whitespace_and_tags() {
        let src = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- top -->\n<root  a = \"1\"\n  b='2' >\n  <item id=\"x\" ></item>\n  <item>text</item>\n  <empty />\n</root>\n";
        assert_eq!(
            minify(src, 1).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><root a=\"1\" b='2'><item id=\"x\"/><item>text</item><empty/></root>"
        );
        assert_eq!(
            minify(src, 0).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><!-- top --><root a=\"1\" b='2'><item id=\"x\"></item><item>text</item><empty/></root>"
        );
    }

    #[test]
    fn mixed_content_and_preserve_are_kept() {
        let src = "<doc>\n  <p>Hello <b>bold</b> <i>world</i></p>\n  <p><b>x</b> <i>y</i></p>\n  <pre xml:space=\"preserve\">\n    <line> a </line>\n  </pre>\n  <v>   </v>\n</doc>";
        let out = minify(src, 1).unwrap();
        assert_eq!(
            out,
            "<doc><p>Hello <b>bold</b> <i>world</i></p><p><b>x</b> <i>y</i></p><pre xml:space=\"preserve\">\n    <line> a </line>\n  </pre><v>   </v></doc>"
        );
    }

    #[test]
    fn dtd_declared_mixed_content_and_entities() {
        let src = "<!DOCTYPE doc [\n  <!ELEMENT para (#PCDATA|em)*>\n  <!ENTITY big \"<!-- ]> -->expanded\">\n]>\n<doc>\n  <para><em>a</em> <em>b</em></para>\n  <x>&big; &amp; &#169;</x>\n</doc>";
        let out = minify(src, 2).unwrap();
        assert!(out.starts_with("<!DOCTYPE doc [\n  <!ELEMENT para (#PCDATA|em)*>"));
        assert!(out.contains("<para><em>a</em> <em>b</em></para>"), "{out}");
        assert!(out.contains("<x>&big; &amp; &#169;</x>"), "entities are never expanded: {out}");
    }

    #[test]
    fn xhtml_subtree_is_text() {
        let src = "<feed><content><div xmlns=\"http://www.w3.org/1999/xhtml\">\n <span>a</span> <span>b</span>\n</div></content>\n</feed>";
        let out = minify(src, 1).unwrap();
        assert!(out.contains("<span>a</span> <span>b</span>\n</div>"), "{out}");
    }

    #[test]
    fn comments_pis_and_quotes() {
        let src = "<?xml version=\"1.0\"?>\n<?xml-stylesheet href=\"s.xsl\"?>\n<?editor cursor=1?>\n<r t=\"say &quot;hi&quot;\" u='it&apos;s'><!-- gone --><a>1<!-- x -->2</a></r>";
        let out = minify(src, 1).unwrap();
        assert_eq!(
            out,
            "<?xml version=\"1.0\"?><?xml-stylesheet href=\"s.xsl\"?><r t='say \"hi\"' u=\"it's\"><a>12</a></r>"
        );
    }

    #[test]
    fn rejects_malformed_xml() {
        for bad in [
            "<a><b></a></b>",
            "<a>",
            "<a></a><b></b>",
            "<a x=\"1\" x=\"2\"/>",
            "<a x=1/>",
            "<a>&nope</a>",
            "text<a/>",
            "<a><!-- a -- b --></a>",
            "<a x=\"<\"/>",
            "<a>]]></a>",
            "<a>\u{1}</a>",
            " <?xml version=\"1.0\"?><a/>",
        ] {
            assert!(matches!(minify(bad, 1), Err(CodecError::Corrupt(_))), "accepted {bad:?}");
        }
        let err = minify("<a>\n  <b>\n</a>", 1).unwrap_err();
        assert!(err.message().contains("line 3"), "{err:?}");
    }

    #[test]
    fn entity_attack_is_inert() {
        let mut src = String::from("<?xml version=\"1.0\"?>\n<!DOCTYPE lolz [\n <!ENTITY lol \"lol\">\n");
        for i in 1..10 {
            let prev = if i == 1 { "lol".to_string() } else { format!("lol{}", i - 1) };
            src.push_str(&format!(" <!ENTITY lol{i} \"{}\">\n", format!("&{prev};").repeat(10)));
        }
        src.push_str("]>\n<lolz>\n  <a>&lol9;</a>\n</lolz>\n");
        let out = minify(&src, 1).unwrap();
        assert!(out.len() < src.len());
        assert!(out.ends_with("<lolz><a>&lol9;</a></lolz>"));
    }

    #[test]
    fn encodings() {
        assert!(matches!(
            minify("<?xml version=\"1.0\" encoding=\"Shift_JIS\"?><a> <b/> </a>", 1),
            Err(CodecError::Unsupported(_))
        ));
        let latin1 = b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>\n<a>\n <b>caf\xE9</b>\n</a>".to_vec();
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("l.xml", latin1, dir.path());
        let out = XmlCodec.compress(&input, &ResolvedConfig::new(), &NullSink).unwrap();
        assert_eq!(
            out.data,
            OutputData::Bytes(b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><a><b>caf\xE9</b></a>".to_vec())
        );
        // U+FFFD is valid text: accepted, with nothing to remove.
        assert!(matches!(minify("<a>\u{FFFD}</a>", 1), Err(CodecError::AlreadyOptimal(_))));
        let dir = tempfile::tempdir().unwrap();
        let bad = InputSource::from_bytes("u.xml", b"<a> <b>\xC3\x28</b> </a>".to_vec(), dir.path());
        assert!(matches!(XmlCodec.compress(&bad, &ResolvedConfig::new(), &NullSink), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff(b"<?xml version=\"1.0\"?>\n<rss version=\"2.0\">"), 100);
        assert_eq!(sniff(b"<config><a/></config>"), 80);
        assert_eq!(sniff(b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\">"), 0);
        assert_eq!(sniff(b"<svg width=\"1\">"), 0);
        assert_eq!(sniff(b"<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">"), 0);
        assert_eq!(sniff(b"<?xml version=\"1.0\" encoding=\"UTF-16\"?><a/>"), 0);
        assert_eq!(sniff(b"<!DOCTYPE html><html>"), 0);
        assert_eq!(sniff(b"hello <world>"), 0);
        assert_eq!(sniff(b"{\"json\": true}"), 0);
    }

    #[test]
    fn already_minified_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("m.xml", b"<a><b/></a>".to_vec(), dir.path());
        let err = XmlCodec.compress(&input, &ResolvedConfig::new(), &NullSink).unwrap_err();
        assert!(matches!(err, CodecError::AlreadyOptimal(ref m) if m.contains("already")), "{err:?}");
    }
}
