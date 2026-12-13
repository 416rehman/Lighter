//! Compact PDF serialisation: only objects reachable from the trailer are written, renumbered in
//! reading order, with minimal token spacing. Non-stream objects go into Zopfli-compressed
//! object streams indexed by a predicted cross-reference stream (PDF 1.5); PDF/A-1 files get a
//! classic table and no object streams, as that part requires.

use std::collections::{HashMap, VecDeque};

use lopdf::{Dictionary, Document, Object, ObjectId, StringFormat};

use crate::deflate::{self, Budget, Framing};
use crate::util::fnv1a64;

/// Objects per object stream; larger streams deflate better, smaller ones load lazily.
const OBJSTM_OBJECTS: usize = 512;
const OBJSTM_BYTES: usize = 1 << 20;

#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub version: String,
    pub object_streams: bool,
}

struct Ser<'a> {
    out: &'a mut Vec<u8>,
    map: &'a HashMap<ObjectId, u32>,
    /// The last byte written is a regular character, so a following one needs a separator.
    regular: bool,
}

fn is_regular(c: u8) -> bool {
    !matches!(
        c,
        b'\0'
            | b'\t'
            | b'\n'
            | b'\x0C'
            | b'\r'
            | b' '
            | b'('
            | b')'
            | b'<'
            | b'>'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'/'
            | b'%'
    )
}

impl Ser<'_> {
    fn token(&mut self, bytes: &[u8]) {
        let Some(&first) = bytes.first() else { return };
        if self.regular && is_regular(first) {
            self.out.push(b' ');
        }
        self.out.extend_from_slice(bytes);
        self.regular = bytes.last().is_some_and(|&c| is_regular(c));
    }

    fn name(&mut self, name: &[u8]) {
        let mut t = Vec::with_capacity(name.len() + 1);
        t.push(b'/');
        for &c in name {
            if (0x21..=0x7E).contains(&c) && is_regular(c) && c != b'#' {
                t.push(c);
            } else {
                t.extend_from_slice(format!("#{c:02X}").as_bytes());
            }
        }
        self.token(&t);
    }

    fn string(&mut self, s: &[u8], format: StringFormat) {
        let escapes = s.iter().filter(|c| matches!(c, b'(' | b')' | b'\\' | b'\r')).count();
        if format == StringFormat::Hexadecimal && s.len() * 2 < s.len() + escapes {
            let mut t = Vec::with_capacity(s.len() * 2 + 2);
            t.push(b'<');
            for b in s {
                t.extend_from_slice(format!("{b:02x}").as_bytes());
            }
            t.push(b'>');
            self.token(&t);
            return;
        }
        let mut t = Vec::with_capacity(s.len() + escapes + 2);
        t.push(b'(');
        for &c in s {
            match c {
                b'(' | b')' | b'\\' => t.extend_from_slice(&[b'\\', c]),
                // A bare CR would be read back as a line end and normalised.
                b'\r' => t.extend_from_slice(b"\\r"),
                _ => t.push(c),
            }
        }
        t.push(b')');
        self.token(&t);
    }

    fn object(&mut self, o: &Object, depth: usize) {
        if depth > 256 {
            self.token(b"null");
            return;
        }
        match o {
            Object::Null => self.token(b"null"),
            Object::Boolean(b) => self.token(if *b { b"true" } else { b"false" }),
            Object::Integer(i) => self.token(i.to_string().as_bytes()),
            Object::Real(r) => self.token(real(*r).as_bytes()),
            Object::Name(n) => self.name(n),
            Object::String(s, f) => self.string(s, *f),
            Object::Array(a) => {
                self.token(b"[");
                for item in a {
                    self.object(item, depth + 1);
                }
                self.token(b"]");
            }
            Object::Dictionary(d) => self.dict(d, depth),
            Object::Reference(id) => match self.map.get(id) {
                Some(n) => self.token(format!("{n} 0 R").as_bytes()),
                None => self.token(b"null"),
            },
            // Streams are only valid as indirect objects.
            Object::Stream(_) => self.token(b"null"),
        }
    }

    fn dict(&mut self, d: &Dictionary, depth: usize) {
        self.token(b"<<");
        for (k, v) in d.iter() {
            // A null value is the same as an absent key.
            if matches!(v, Object::Null) {
                continue;
            }
            self.name(k);
            self.object(v, depth + 1);
        }
        self.token(b">>");
    }
}

/// Shortest decimal that reads back as the same value, without exponent or leading zero.
fn real(v: f64) -> String {
    if !v.is_finite() || v.abs() < 1e-10 {
        return "0".into();
    }
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    let s = format!("{v}");
    if let Some(rest) = s.strip_prefix("0.") {
        format!(".{rest}")
    } else if let Some(rest) = s.strip_prefix("-0.") {
        format!("-.{rest}")
    } else {
        s
    }
}

/// Reachable objects in breadth-first order from the catalog (then the info dictionary).
fn reachable(doc: &Document) -> Vec<ObjectId> {
    fn refs(o: &Object, out: &mut Vec<ObjectId>, depth: usize) {
        if depth > 256 {
            return;
        }
        match o {
            Object::Reference(id) => out.push(*id),
            Object::Array(a) => a.iter().for_each(|x| refs(x, out, depth + 1)),
            Object::Dictionary(d) => d.iter().for_each(|(_, x)| refs(x, out, depth + 1)),
            Object::Stream(s) => s.dict.iter().for_each(|(_, x)| refs(x, out, depth + 1)),
            _ => {}
        }
    }
    let mut order = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut queue = VecDeque::new();
    for key in [b"Root".as_slice(), b"Info"] {
        if let Ok(Object::Reference(id)) = doc.trailer.get(key) {
            queue.push_back(*id);
        }
    }
    let mut scratch = Vec::new();
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id) {
            continue;
        }
        let Some(o) = doc.objects.get(&id) else { continue };
        order.push(id);
        scratch.clear();
        refs(o, &mut scratch, 0);
        queue.extend(scratch.iter().copied().filter(|r| !seen.contains(r)));
    }
    order
}

fn serialize(o: &Object, map: &HashMap<ObjectId, u32>) -> Vec<u8> {
    let mut out = Vec::new();
    Ser { out: &mut out, map, regular: false }.object(o, 0);
    out
}

fn write_stream(out: &mut Vec<u8>, num: u32, dict: &Dictionary, content: &[u8], map: &HashMap<ObjectId, u32>) {
    out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
    let mut d = dict.clone();
    d.set("Length", content.len() as i64);
    Ser { out, map, regular: false }.dict(&d, 0);
    out.extend_from_slice(b"stream\n");
    out.extend_from_slice(content);
    out.extend_from_slice(b"\nendstream\nendobj\n");
}

fn bytes_for(v: u64) -> usize {
    (((64 - v.leading_zeros()) as usize).div_ceil(8)).max(1)
}

/// Where each object number lives in the output.
#[derive(Clone, Copy)]
enum Entry {
    Free,
    Offset(u64),
    Compressed { stream: u32, index: u32 },
}

pub(crate) fn write(doc: &Document, opts: &Options, budget: &mut Budget) -> Vec<u8> {
    let order = reachable(doc);
    let map: HashMap<ObjectId, u32> = order.iter().enumerate().map(|(i, id)| (*id, i as u32 + 1)).collect();
    let mut out = Vec::with_capacity(1 << 16);
    out.extend_from_slice(format!("%PDF-{}\n", opts.version).as_bytes());
    // A comment of high bytes marks the file as binary for transfer tools.
    out.extend_from_slice(b"%\xE2\xE3\xCF\xD3\n");
    let mut entries = vec![Entry::Free; order.len() + 1];
    let mut next = order.len() as u32 + 1;

    let mut pending: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut pending_bytes = 0usize;
    let flush = |pending: &mut Vec<(u32, Vec<u8>)>,
                 out: &mut Vec<u8>,
                 entries: &mut Vec<Entry>,
                 next: &mut u32,
                 budget: &mut Budget| {
        if pending.is_empty() {
            return;
        }
        let num = *next;
        *next += 1;
        let mut header = Vec::new();
        let mut body = Vec::new();
        for (i, (n, data)) in pending.iter().enumerate() {
            header.extend_from_slice(format!("{n} {} ", body.len()).as_bytes());
            body.extend_from_slice(data);
            body.push(b' ');
            entries[*n as usize] = Entry::Compressed { stream: num, index: i as u32 };
        }
        let first = header.len();
        header.extend_from_slice(&body);
        let compressed = deflate::compress(&header, Framing::Zlib, budget);
        let mut d = Dictionary::new();
        d.set("Type", Object::Name(b"ObjStm".to_vec()));
        d.set("N", pending.len() as i64);
        d.set("First", first as i64);
        d.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        entries.push(Entry::Offset(out.len() as u64));
        write_stream(out, num, &d, &compressed, &HashMap::new());
        pending.clear();
    };

    for (i, id) in order.iter().enumerate() {
        let num = i as u32 + 1;
        match &doc.objects[id] {
            Object::Stream(s) => {
                entries[num as usize] = Entry::Offset(out.len() as u64);
                write_stream(&mut out, num, &s.dict, &s.content, &map);
            }
            o if opts.object_streams => {
                let data = serialize(o, &map);
                pending_bytes += data.len();
                pending.push((num, data));
                if pending.len() >= OBJSTM_OBJECTS || pending_bytes >= OBJSTM_BYTES {
                    flush(&mut pending, &mut out, &mut entries, &mut next, budget);
                    pending_bytes = 0;
                }
            }
            o => {
                entries[num as usize] = Entry::Offset(out.len() as u64);
                out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
                out.extend_from_slice(&serialize(o, &map));
                out.extend_from_slice(b"\nendobj\n");
            }
        }
    }
    flush(&mut pending, &mut out, &mut entries, &mut next, budget);

    let mut trailer = Dictionary::new();
    for key in [b"Root".as_slice(), b"Info"] {
        if let Ok(v @ Object::Reference(id)) = doc.trailer.get(key)
            && map.contains_key(id)
        {
            trailer.set(key.to_vec(), v.clone());
        }
    }
    let id = match doc.trailer.get(b"ID") {
        Ok(Object::Array(a)) if a.len() == 2 && a.iter().all(|x| matches!(x, Object::String(..))) => {
            Object::Array(a.clone())
        }
        _ => {
            let h = |seed| {
                fnv1a64(&out, seed)
                    .to_be_bytes()
                    .iter()
                    .chain(&fnv1a64(&out, seed ^ 0xA5A5).to_be_bytes())
                    .copied()
                    .collect::<Vec<u8>>()
            };
            let first = h(1);
            Object::Array(vec![
                Object::String(first.clone(), StringFormat::Hexadecimal),
                Object::String(first, StringFormat::Hexadecimal),
            ])
        }
    };
    trailer.set("ID", id);

    if opts.object_streams {
        let xref_num = next;
        let xref_offset = out.len() as u64;
        entries.push(Entry::Offset(xref_offset));
        let max_field = entries
            .iter()
            .map(|e| match e {
                Entry::Free => 0,
                Entry::Offset(o) => *o,
                Entry::Compressed { stream, .. } => u64::from(*stream),
            })
            .max()
            .unwrap_or(0);
        let max_index =
            entries.iter().map(|e| if let Entry::Compressed { index, .. } = e { *index } else { 0 }).max().unwrap_or(0);
        let w2 = bytes_for(max_field);
        let w3 = bytes_for(u64::from(max_index)).max(2);
        let row = 1 + w2 + w3;
        let mut rows = Vec::with_capacity(entries.len() * row);
        let push = |rows: &mut Vec<u8>, v: u64, w: usize| rows.extend_from_slice(&v.to_be_bytes()[8 - w..]);
        for (n, e) in entries.iter().enumerate() {
            match e {
                Entry::Free => {
                    rows.push(0);
                    push(&mut rows, 0, w2);
                    push(&mut rows, if n == 0 { 65535 } else { 0 }, w3);
                }
                Entry::Offset(o) => {
                    rows.push(1);
                    push(&mut rows, *o, w2);
                    push(&mut rows, 0, w3);
                }
                Entry::Compressed { stream, index } => {
                    rows.push(2);
                    push(&mut rows, u64::from(*stream), w2);
                    push(&mut rows, u64::from(*index), w3);
                }
            }
        }
        // PNG "Up" prediction turns the mostly-increasing offsets into small deltas.
        let mut predicted = Vec::with_capacity(rows.len() + rows.len() / row);
        for (i, r) in rows.chunks(row).enumerate() {
            predicted.push(2);
            for (j, &b) in r.iter().enumerate() {
                let up = if i == 0 { 0 } else { rows[(i - 1) * row + j] };
                predicted.push(b.wrapping_sub(up));
            }
        }
        let data = deflate::compress(&predicted, Framing::Zlib, budget);
        let mut d = trailer;
        d.set("Type", Object::Name(b"XRef".to_vec()));
        d.set("Size", entries.len() as i64);
        d.set("W", Object::Array(vec![1.into(), (w2 as i64).into(), (w3 as i64).into()]));
        d.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let mut parms = Dictionary::new();
        parms.set("Predictor", 12);
        parms.set("Columns", row as i64);
        d.set("DecodeParms", parms);
        write_stream(&mut out, xref_num, &d, &data, &map);
        out.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
    } else {
        let xref_offset = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n", entries.len()).as_bytes());
        for e in &entries {
            let line = match e {
                Entry::Offset(o) => format!("{o:010} 00000 n\r\n"),
                _ => "0000000000 65535 f\r\n".to_owned(),
            };
            out.extend_from_slice(line.as_bytes());
        }
        trailer.set("Size", entries.len() as i64);
        out.extend_from_slice(b"trailer\n");
        Ser { out: &mut out, map: &map, regular: false }.dict(&trailer, 0);
        out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{Stream, dictionary};

    fn sample() -> Document {
        let mut doc = Document::with_version("1.4");
        let content =
            doc.add_object(Stream::new(dictionary! {}, b"BT /F1 24 Tf 72 700 Td (Hi \\(there\\)) Tj ET".to_vec()));
        let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" });
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), Object::Real(612.5), 792.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
            "Odd#Name" => Object::String(b"a(b)\r\\".to_vec(), StringFormat::Literal),
            "Missing" => Object::Reference((999, 0)),
        });
        doc.objects.insert(
            pages,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.add_object(dictionary! { "Unreferenced" => true });
        doc.trailer.set("Root", catalog);
        doc
    }

    #[test]
    fn reals_are_compact_and_exact() {
        assert_eq!(real(0.5), ".5");
        assert_eq!(real(-0.25), "-.25");
        assert_eq!(real(612.0), "612");
        assert_eq!(real(666.99219), "666.99219");
        assert_eq!(real(f64::NAN), "0");
        assert_eq!(real(1e-12), "0");
    }

    #[test]
    fn both_layouts_reload_identically() {
        for object_streams in [true, false] {
            let doc = sample();
            let bytes = write(&doc, &Options { version: "1.7".into(), object_streams }, &mut Budget::new());
            let back =
                Document::load_mem_with_options(&bytes, lopdf::LoadOptions { strict: true, ..Default::default() })
                    .unwrap_or_else(|e| {
                        panic!("object_streams={object_streams}: {e}\n{}", String::from_utf8_lossy(&bytes))
                    });
            assert_eq!(back.get_pages().len(), 1);
            assert_eq!(
                back.objects.values().filter(|o| matches!(o, Object::Dictionary(d) if d.has(b"Unreferenced"))).count(),
                0
            );
            let page_id = *back.get_pages().values().next().unwrap();
            let page = back.get_object(page_id).unwrap().as_dict().unwrap();
            assert_eq!(page.get(b"Odd#Name").unwrap().as_str().unwrap(), b"a(b)\r\\");
            assert!(matches!(page.get(b"Missing"), Ok(Object::Null) | Err(_)));
            let mb = page.get(b"MediaBox").unwrap().as_array().unwrap();
            assert_eq!(mb[2].as_float_f64().unwrap(), 612.5);
            let content = back.get_page_content(page_id);
            assert!(content.windows(5).any(|w| w == b"there"));
            assert!(back.trailer.get(b"ID").is_ok());
        }
    }

    #[test]
    fn object_streams_shrink_the_file() {
        let mut doc = sample();
        let pages = doc.catalog().unwrap().get(b"Pages").unwrap().as_reference().unwrap();
        let mut kids = Vec::new();
        for i in 0..300 {
            let p = doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages, "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()], "Rotate" => (i % 4) * 90 });
            kids.push(Object::Reference(p));
        }
        let count = kids.len() as i64;
        doc.objects
            .insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count }));
        let packed = write(&doc, &Options { version: "1.7".into(), object_streams: true }, &mut Budget::new());
        let classic = write(&doc, &Options { version: "1.4".into(), object_streams: false }, &mut Budget::new());
        assert!(packed.len() * 3 < classic.len(), "{} vs {}", packed.len(), classic.len());
        let back = Document::load_mem(&packed).unwrap();
        assert_eq!(back.get_pages().len(), 300);
    }
}
