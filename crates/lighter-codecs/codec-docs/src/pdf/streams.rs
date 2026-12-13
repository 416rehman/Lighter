//! Lossless recompression of every other stream: generic filter layers are decoded (a PNG/TIFF
//! predictor on the last one is kept) and the data deflated at maximum, or Brotli-compressed when
//! asked. A stream changes only when it gets smaller.

use std::borrow::Cow;
use std::collections::HashSet;

use lighter_plugin_sdk::{CodecError, ProgressSink};
use lopdf::{Dictionary, Document, Object, ObjectId};

use super::filters::{self, Filter};
use crate::deflate::{self, Budget, Framing};
use crate::limits::MAX_STREAM_DECODED;
use crate::util::{Stage, check_cancel};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Report {
    pub recompressed: usize,
    pub bytes_saved: usize,
}

fn skip(dict: &Dictionary) -> bool {
    let ty = dict.get(b"Type").and_then(Object::as_name).unwrap_or_default();
    // PDF/A forbids filters on metadata streams, and readers locate them uncompressed.
    matches!(ty, b"Metadata" | b"XRef" | b"ObjStm") || dict.has(b"F")
}

fn is_image(dict: &Dictionary) -> bool {
    dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|s| s == b"Image")
}

pub(crate) fn recompress(
    doc: &mut Document,
    handled: &HashSet<ObjectId>,
    brotli: bool,
    budget: &mut Budget,
    stage: &Stage<'_>,
    sink: &dyn ProgressSink,
) -> Result<Report, CodecError> {
    let ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter(|(id, o)| matches!(o, Object::Stream(s) if !skip(&s.dict)) && !handled.contains(id))
        .map(|(id, _)| *id)
        .collect();
    let mut report = Report::default();
    for (n, id) in ids.iter().enumerate() {
        if n % 16 == 0 {
            check_cancel(sink)?;
            stage.report(n as u64, ids.len() as u64);
        }
        if let Some((dict, content)) = recompress_one(doc, *id, brotli, budget) {
            let Some(Object::Stream(s)) = doc.objects.get_mut(id) else { continue };
            report.recompressed += 1;
            report.bytes_saved += s.content.len() - content.len();
            s.dict = dict;
            s.content = content;
        }
    }
    stage.report(1, 1);
    Ok(report)
}

/// The stream's smaller lossless encoding, if there is one.
pub(crate) fn recompress_one(
    doc: &Document,
    id: ObjectId,
    brotli: bool,
    budget: &mut Budget,
) -> Option<(Dictionary, Vec<u8>)> {
    let Some(Object::Stream(s)) = doc.objects.get(&id) else { return None };
    let chain = filters::chain(doc, &s.dict)?;
    let k = chain.generic_prefix();
    let rest = &chain.filters[k..];
    if rest.iter().any(|f| matches!(f, Filter::Other | Filter::Brotli)) {
        return None;
    }
    let image_codec = !rest.is_empty();
    // DCT, JBIG2, JPX and CCITT data does not deflate; only wrapping layers can go.
    if image_codec && k == 0 {
        return None;
    }
    let (data, kept) = if k == 0 {
        (Cow::Borrowed(s.content.as_slice()), None)
    } else {
        let (decoded, kept) = filters::decode(&s.content, &chain, k, true, MAX_STREAM_DECODED).ok()?;
        (Cow::Owned(decoded), kept)
    };
    let mut names: Vec<Object> = Vec::new();
    let mut parms: Vec<Object> = Vec::new();
    let content = if image_codec {
        data.into_owned()
    } else if brotli && kept.is_none() && !is_image(&s.dict) {
        names.push(Object::Name(b"BrotliDecode".to_vec()));
        parms.push(Object::Null);
        deflate::brotli(&data)
    } else {
        names.push(Object::Name(b"FlateDecode".to_vec()));
        parms.push(kept.map_or(Object::Null, Object::Dictionary));
        deflate::compress(&data, Framing::Zlib, budget)
    };
    if content.len() >= s.content.len() {
        return None;
    }
    for i in k..chain.filters.len() {
        names.push(Object::Name(chain.names[i].clone()));
        parms.push(chain.parms[i].clone().map_or(Object::Null, Object::Dictionary));
    }
    let mut dict = s.dict.clone();
    for key in [b"Filter".as_slice(), b"DecodeParms", b"DL"] {
        dict.remove(key);
    }
    match names.len() {
        0 => {}
        1 => {
            dict.set("Filter", names.remove(0));
            if !matches!(parms[0], Object::Null) {
                dict.set("DecodeParms", parms.remove(0));
            }
        }
        _ => {
            dict.set("Filter", Object::Array(names));
            if parms.iter().any(|p| !matches!(p, Object::Null)) {
                dict.set("DecodeParms", Object::Array(parms));
            }
        }
    }
    Some((dict, content))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::NullSink;
    use lopdf::{Stream, dictionary};

    fn content() -> Vec<u8> {
        (0..400)
            .flat_map(|i| format!("BT /F1 12 Tf 72 {} Td (Line {i} of text) Tj ET\n", 700 - i).into_bytes())
            .collect()
    }

    fn decoded(doc: &Document, id: ObjectId) -> Vec<u8> {
        let s = doc.objects[&id].as_stream().unwrap();
        let chain = filters::chain(doc, &s.dict).unwrap();
        filters::decode_all(&s.content, &chain, 1 << 24).unwrap()
    }

    #[test]
    fn recompresses_and_keeps_content() {
        let mut doc = Document::with_version("1.7");
        let plain = doc.add_object(Stream::new(dictionary! {}, content()));
        let weak = doc.add_object(Stream::new(
            dictionary! { "Filter" => "FlateDecode" },
            deflate::zlib_rs(&content(), Framing::Zlib, 1),
        ));
        let hex: Vec<u8> = content().iter().flat_map(|b| format!("{b:02x}").into_bytes()).chain(*b">").collect();
        let layered = doc.add_object(Stream::new(dictionary! { "Filter" => "ASCIIHexDecode" }, hex));
        let meta = doc.add_object(Stream::new(dictionary! { "Type" => "Metadata", "Subtype" => "XML" }, content()));
        let mut budget = Budget::new();
        let report =
            recompress(&mut doc, &HashSet::new(), false, &mut budget, &Stage::new(&NullSink, 0, 1), &NullSink).unwrap();
        assert_eq!(report.recompressed, 3);
        for id in [plain, weak, layered] {
            assert_eq!(decoded(&doc, id), content());
            assert_eq!(
                doc.objects[&id].as_stream().unwrap().dict.get(b"Filter").unwrap().as_name().unwrap(),
                b"FlateDecode"
            );
        }
        assert!(!doc.objects[&meta].as_stream().unwrap().dict.has(b"Filter"));
    }

    #[test]
    fn predictor_and_image_codecs_are_preserved() {
        let mut doc = Document::with_version("1.7");
        let rows: Vec<u8> = (0..64u32).flat_map(|r| (0..64u32).map(move |c| (r * 3 + c) as u8)).collect();
        let predicted = crate::imageutil::png_predict(&rows, 64, 1);
        let parms = dictionary! { "Predictor" => 15, "Columns" => 64 };
        let id = doc.add_object(Stream::new(
            dictionary! { "Filter" => "FlateDecode", "DecodeParms" => parms },
            deflate::zlib_rs(&predicted, Framing::Zlib, 1),
        ));
        let jpeg = crate::imageutil::encode_jpeg(&crate::imageutil::tests::photo(32, 32, 1), 80).unwrap();
        let hex: Vec<u8> = jpeg.iter().flat_map(|b| format!("{b:02x}").into_bytes()).collect();
        let dct = doc.add_object(Stream::new(
            dictionary! { "Filter" => vec![Object::Name(b"AHx".to_vec()), Object::Name(b"DCTDecode".to_vec())] },
            hex,
        ));
        let mut budget = Budget::new();
        recompress(&mut doc, &HashSet::new(), true, &mut budget, &Stage::new(&NullSink, 0, 1), &NullSink).unwrap();
        assert_eq!(decoded_with_predictor(&doc, id), rows);
        let s = doc.objects[&dct].as_stream().unwrap();
        assert_eq!(s.dict.get(b"Filter").unwrap().as_name().unwrap(), b"DCTDecode");
        assert_eq!(s.content, jpeg);
    }

    fn decoded_with_predictor(doc: &Document, id: ObjectId) -> Vec<u8> {
        let s = doc.objects[&id].as_stream().unwrap();
        let chain = filters::chain(doc, &s.dict).unwrap();
        assert_eq!(chain.filters, [Filter::Flate], "brotli is never used under a predictor");
        filters::decode_all(&s.content, &chain, 1 << 24).unwrap()
    }

    #[test]
    fn brotli_mode_uses_brotli_for_content() {
        let mut doc = Document::with_version("1.7");
        let id = doc.add_object(Stream::new(dictionary! {}, content()));
        let mut budget = Budget::new();
        recompress(&mut doc, &HashSet::new(), true, &mut budget, &Stage::new(&NullSink, 0, 1), &NullSink).unwrap();
        let s = doc.objects[&id].as_stream().unwrap();
        assert_eq!(s.dict.get(b"Filter").unwrap().as_name().unwrap(), b"BrotliDecode");
        let mut out = Vec::new();
        brotli::BrotliDecompress(&mut s.content.as_slice(), &mut out).unwrap();
        assert_eq!(out, content());
    }
}
