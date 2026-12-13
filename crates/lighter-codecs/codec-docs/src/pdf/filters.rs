//! PDF stream filters: chain parsing and the decoders the optimiser needs (Flate, LZW,
//! RunLength, ASCIIHex, ASCII85) plus TIFF and PNG predictors. Image codecs (DCT, JPX, JBIG2,
//! CCITT) are never decoded here; a chain is decoded up to the first of them.

use lopdf::{Dictionary, Document, Object};

use crate::deflate::{self, Framing, InflateError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Filter {
    Flate,
    Lzw,
    RunLength,
    AsciiHex,
    Ascii85,
    Dct,
    Jpx,
    Jbig2,
    Ccitt,
    Brotli,
    /// Crypt or a filter this crate does not know.
    Other,
}

impl Filter {
    pub(crate) fn from_name(name: &[u8]) -> Filter {
        match name {
            b"FlateDecode" | b"Fl" => Filter::Flate,
            b"LZWDecode" | b"LZW" => Filter::Lzw,
            b"RunLengthDecode" | b"RL" => Filter::RunLength,
            b"ASCIIHexDecode" | b"AHx" => Filter::AsciiHex,
            b"ASCII85Decode" | b"A85" => Filter::Ascii85,
            b"DCTDecode" | b"DCT" => Filter::Dct,
            b"JPXDecode" => Filter::Jpx,
            b"JBIG2Decode" => Filter::Jbig2,
            b"CCITTFaxDecode" | b"CCF" => Filter::Ccitt,
            b"BrotliDecode" => Filter::Brotli,
            _ => Filter::Other,
        }
    }

    /// General-purpose filters this crate can decode.
    pub(crate) fn is_generic(self) -> bool {
        matches!(self, Filter::Flate | Filter::Lzw | Filter::RunLength | Filter::AsciiHex | Filter::Ascii85)
    }
}

/// A stream's filters with their decode parameters (resolved, `None` when absent or null).
#[derive(Debug, Clone, Default)]
pub(crate) struct Chain {
    pub filters: Vec<Filter>,
    pub names: Vec<Vec<u8>>,
    pub parms: Vec<Option<Dictionary>>,
}

impl Chain {
    pub(crate) fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    /// Number of leading generic filters.
    pub(crate) fn generic_prefix(&self) -> usize {
        self.filters.iter().take_while(|f| f.is_generic()).count()
    }

    pub(crate) fn last(&self) -> Option<Filter> {
        self.filters.last().copied()
    }
}

pub(crate) fn resolve<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    let mut cur = obj;
    for _ in 0..16 {
        match cur {
            Object::Reference(id) => match doc.objects.get(id) {
                Some(o) => cur = o,
                None => return &Object::Null,
            },
            _ => return cur,
        }
    }
    &Object::Null
}

/// The filter chain of a stream dictionary; `None` when it is malformed.
pub(crate) fn chain(doc: &Document, dict: &Dictionary) -> Option<Chain> {
    // In a stream dictionary `/F` and `/DP` name an external file and its filters, never the
    // stream's own; the abbreviations apply to inline images only, which are not decoded here.
    let filter = dict.get(b"Filter").map(|f| resolve(doc, f)).unwrap_or(&Object::Null);
    let names: Vec<Vec<u8>> = match filter {
        Object::Null => Vec::new(),
        Object::Name(n) => vec![n.clone()],
        Object::Array(a) => {
            a.iter().map(|f| resolve(doc, f).as_name().ok().map(<[u8]>::to_vec)).collect::<Option<Vec<_>>>()?
        }
        _ => return None,
    };
    let parms_obj = dict.get(b"DecodeParms").map(|p| resolve(doc, p)).unwrap_or(&Object::Null);
    let parms: Vec<Option<Dictionary>> = match parms_obj {
        Object::Null => vec![None; names.len()],
        Object::Dictionary(d) => {
            let mut v = vec![None; names.len()];
            if let Some(first) = v.first_mut() {
                *first = Some(d.clone());
            }
            v
        }
        Object::Array(a) => {
            let mut v: Vec<Option<Dictionary>> = a.iter().map(|p| resolve(doc, p).as_dict().ok().cloned()).collect();
            v.resize(names.len(), None);
            v
        }
        _ => vec![None; names.len()],
    };
    Some(Chain { filters: names.iter().map(|n| Filter::from_name(n)).collect(), names, parms })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeError {
    Limit,
    Corrupt,
    Unsupported,
}

impl From<InflateError> for DecodeError {
    fn from(e: InflateError) -> Self {
        match e {
            InflateError::Limit => DecodeError::Limit,
            InflateError::Corrupt => DecodeError::Corrupt,
        }
    }
}

/// Predictor parameters (`/Predictor`, `/Colors`, `/BitsPerComponent`, `/Columns`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Predictor {
    pub predictor: i64,
    pub colors: usize,
    pub bpc: usize,
    pub columns: usize,
}

impl Predictor {
    pub(crate) fn from_parms(parms: Option<&Dictionary>) -> Predictor {
        let get = |k: &[u8], d: i64| parms.and_then(|p| p.get(k).ok()).and_then(|v| v.as_i64().ok()).unwrap_or(d);
        Predictor {
            predictor: get(b"Predictor", 1),
            colors: get(b"Colors", 1).clamp(1, 32) as usize,
            bpc: get(b"BitsPerComponent", 8).clamp(1, 16) as usize,
            columns: get(b"Columns", 1).clamp(1, 1 << 24) as usize,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.predictor >= 2
    }

    fn row_bytes(&self) -> usize {
        (self.colors * self.bpc * self.columns).div_ceil(8)
    }

    fn bpp(&self) -> usize {
        (self.colors * self.bpc).div_ceil(8).max(1)
    }

    /// Reverses the predictor.
    pub(crate) fn undo(&self, data: &[u8]) -> Result<Vec<u8>, DecodeError> {
        match self.predictor {
            0 | 1 => Ok(data.to_vec()),
            2 => tiff_undo(data, self),
            10..=15 => unpredict_png(data, self.row_bytes(), self.bpp()).ok_or(DecodeError::Corrupt),
            _ => Err(DecodeError::Unsupported),
        }
    }
}

fn tiff_undo(data: &[u8], p: &Predictor) -> Result<Vec<u8>, DecodeError> {
    let row = p.row_bytes();
    let mut out = data.to_vec();
    match p.bpc {
        8 => {
            for line in out.chunks_mut(row) {
                for i in p.colors..line.len() {
                    line[i] = line[i].wrapping_add(line[i - p.colors]);
                }
            }
        }
        16 => {
            let stride = p.colors * 2;
            for line in out.chunks_mut(row) {
                let mut i = stride;
                while i + 1 < line.len() {
                    let prev = u16::from_be_bytes([line[i - stride], line[i - stride + 1]]);
                    let cur = u16::from_be_bytes([line[i], line[i + 1]]).wrapping_add(prev);
                    line[i..i + 2].copy_from_slice(&cur.to_be_bytes());
                    i += 2;
                }
            }
        }
        _ => return Err(DecodeError::Unsupported),
    }
    Ok(out)
}

/// Reverses PNG row filters. Each row is a filter-type byte followed by `row_bytes` bytes; a
/// trailing partial row is decoded as far as it goes. Rows are undone in place in the output, so
/// memory stays within the input's size whatever `/Columns` claims.
pub(crate) fn unpredict_png(data: &[u8], row_bytes: usize, bpp: usize) -> Option<Vec<u8>> {
    if row_bytes == 0 {
        return None;
    }
    let stride = row_bytes.checked_add(1)?;
    let mut out = Vec::with_capacity(data.len() - data.len().div_ceil(stride));
    let mut prev_start = None;
    for chunk in data.chunks(stride) {
        let (&kind, src) = chunk.split_first()?;
        let start = out.len();
        out.extend_from_slice(src);
        let (done, cur) = out.split_at_mut(start);
        // Every row before the last is complete, so the previous row is exactly `row_bytes` long.
        let prev: Option<&[u8]> = prev_start.map(|p: usize| &done[p..]);
        let up = |i: usize| prev.map_or(0, |p| p[i]);
        match kind {
            0 => {}
            1 => {
                for i in bpp..cur.len() {
                    cur[i] = cur[i].wrapping_add(cur[i - bpp]);
                }
            }
            2 => {
                if let Some(p) = prev {
                    cur.iter_mut().zip(p).for_each(|(c, u)| *c = c.wrapping_add(*u));
                }
            }
            3 => {
                for i in 0..cur.len() {
                    let left = if i >= bpp { u16::from(cur[i - bpp]) } else { 0 };
                    cur[i] = cur[i].wrapping_add(((left + u16::from(up(i))) / 2) as u8);
                }
            }
            4 => {
                for i in 0..cur.len() {
                    let (a, c) = if i >= bpp { (cur[i - bpp], up(i - bpp)) } else { (0, 0) };
                    cur[i] = cur[i].wrapping_add(paeth(a, up(i), c));
                }
            }
            _ => return None,
        }
        prev_start = Some(start);
    }
    Some(out)
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = ((p - i16::from(a)).abs(), (p - i16::from(b)).abs(), (p - i16::from(c)).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Decodes one generic filter without undoing a predictor.
fn decode_one(filter: Filter, parms: Option<&Dictionary>, data: &[u8], limit: usize) -> Result<Vec<u8>, DecodeError> {
    match filter {
        Filter::Flate => Ok(deflate::inflate(data, Framing::Zlib, limit)?),
        Filter::Lzw => {
            let early = parms.and_then(|p| p.get(b"EarlyChange").ok()).and_then(|v| v.as_i64().ok()).unwrap_or(1);
            lzw(data, early != 0, limit)
        }
        Filter::RunLength => run_length(data, limit),
        Filter::AsciiHex => ascii_hex(data),
        Filter::Ascii85 => ascii85(data),
        _ => Err(DecodeError::Unsupported),
    }
}

/// Decodes the first `upto` filters of `chain` (all must be generic). With `keep_last_predictor`
/// a predictor on the last decoded filter is left in place, so the bytes can be re-deflated
/// under the same `/DecodeParms`; the returned parameters are then those to keep.
pub(crate) fn decode(
    data: &[u8],
    chain: &Chain,
    upto: usize,
    keep_last_predictor: bool,
    limit: usize,
) -> Result<(Vec<u8>, Option<Dictionary>), DecodeError> {
    let mut cur: Vec<u8> = data.to_vec();
    let mut kept = None;
    for i in 0..upto.min(chain.filters.len()) {
        let filter = chain.filters[i];
        if !filter.is_generic() {
            return Err(DecodeError::Unsupported);
        }
        let parms = chain.parms[i].as_ref();
        cur = decode_one(filter, parms, &cur, limit)?;
        if matches!(filter, Filter::Flate | Filter::Lzw) {
            let predictor = Predictor::from_parms(parms);
            if predictor.is_active() {
                if keep_last_predictor && i + 1 == upto {
                    kept = parms.cloned();
                } else {
                    cur = predictor.undo(&cur)?;
                }
            }
        }
        if cur.len() > limit {
            return Err(DecodeError::Limit);
        }
    }
    Ok((cur, kept))
}

/// Fully decodes a stream whose filters are all generic.
pub(crate) fn decode_all(data: &[u8], chain: &Chain, limit: usize) -> Result<Vec<u8>, DecodeError> {
    if chain.generic_prefix() != chain.filters.len() {
        return Err(DecodeError::Unsupported);
    }
    decode(data, chain, chain.filters.len(), false, limit).map(|(d, _)| d)
}

fn lzw(data: &[u8], early_change: bool, limit: usize) -> Result<Vec<u8>, DecodeError> {
    use weezl::{BitOrder, LzwStatus, decode::Decoder};
    let mut decoder =
        if early_change { Decoder::with_tiff_size_switch(BitOrder::Msb, 8) } else { Decoder::new(BitOrder::Msb, 8) };
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut input = data;
    loop {
        let r = decoder.decode_bytes(input, &mut buf);
        out.extend_from_slice(&buf[..r.consumed_out]);
        input = &input[r.consumed_in..];
        if out.len() > limit {
            return Err(DecodeError::Limit);
        }
        match r.status {
            Ok(LzwStatus::Done) => return Ok(out),
            // Writers often omit the end-of-data code; running out of input ends the stream.
            Ok(LzwStatus::NoProgress) => return if out.is_empty() { Err(DecodeError::Corrupt) } else { Ok(out) },
            Ok(LzwStatus::Ok) => {
                if input.is_empty() && r.consumed_out == 0 {
                    return Ok(out);
                }
            }
            Err(_) => return Err(DecodeError::Corrupt),
        }
    }
}

fn run_length(data: &[u8], limit: usize) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::with_capacity(data.len() * 2);
    let mut i = 0;
    while i < data.len() {
        let n = data[i];
        i += 1;
        match n {
            128 => break,
            0..=127 => {
                let len = usize::from(n) + 1;
                let end = (i + len).min(data.len());
                out.extend_from_slice(&data[i..end]);
                i = end;
            }
            _ => {
                let Some(&b) = data.get(i) else { break };
                out.extend(std::iter::repeat_n(b, 257 - usize::from(n)));
                i += 1;
            }
        }
        if out.len() > limit {
            return Err(DecodeError::Limit);
        }
    }
    Ok(out)
}

fn ascii_hex(data: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut high: Option<u8> = None;
    for &c in data {
        if c == b'>' {
            break;
        }
        if c.is_ascii_whitespace() || c == 0 {
            continue;
        }
        let v = (c as char).to_digit(16).ok_or(DecodeError::Corrupt)? as u8;
        match high.take() {
            Some(h) => out.push(h << 4 | v),
            None => high = Some(v),
        }
    }
    if let Some(h) = high {
        out.push(h << 4);
    }
    Ok(out)
}

fn ascii85(data: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::with_capacity(data.len() * 4 / 5);
    let mut group = [0u32; 5];
    let mut n = 0;
    let body = data.strip_prefix(b"<~").unwrap_or(data);
    for &c in body {
        match c {
            b'~' => break,
            b'z' if n == 0 => out.extend_from_slice(&[0, 0, 0, 0]),
            b'!'..=b'u' => {
                group[n] = u32::from(c - b'!');
                n += 1;
                if n == 5 {
                    let v = group.iter().try_fold(0u32, |acc, &d| acc.checked_mul(85)?.checked_add(d));
                    out.extend_from_slice(&v.ok_or(DecodeError::Corrupt)?.to_be_bytes());
                    n = 0;
                }
            }
            c if c.is_ascii_whitespace() || c == 0 => {}
            _ => return Err(DecodeError::Corrupt),
        }
    }
    if n > 1 {
        for slot in group.iter_mut().skip(n) {
            *slot = 84;
        }
        let v =
            group.iter().try_fold(0u32, |acc, &d| acc.checked_mul(85)?.checked_add(d)).ok_or(DecodeError::Corrupt)?;
        out.extend_from_slice(&v.to_be_bytes()[..n - 1]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    #[test]
    fn ascii_filters() {
        assert_eq!(ascii_hex(b"48 65 6c6C6f>").unwrap(), b"Hello");
        assert_eq!(ascii_hex(b"7>").unwrap(), [0x70]);
        assert_eq!(ascii85(b"<~87cURD]i,\"Ebo80~>").unwrap(), b"Hello World!");
        assert_eq!(ascii85(b"z~>").unwrap(), [0, 0, 0, 0]);
        assert_eq!(ascii85(b"87cUR~>").unwrap(), b"Hell");
        assert!(ascii85(b"{{{").is_err());
    }

    #[test]
    fn run_length_and_lzw() {
        assert_eq!(run_length(&[2, b'a', b'b', b'c', 254, b'x', 128], 100).unwrap(), b"abcxxx");
        assert_eq!(run_length(&[255, 0], 1).unwrap_err(), DecodeError::Limit);
        // "-----A---B" from the PDF reference LZW example, with EarlyChange 1.
        let encoded = [0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];
        assert_eq!(lzw(&encoded, true, 1000).unwrap(), b"-----A---B");
    }

    #[test]
    fn chain_with_predictor() {
        let rows: Vec<u8> = (0..4u8).flat_map(|r| (0..6u8).map(move |c| r * 10 + c)).collect();
        let predicted = crate::imageutil::png_predict(&rows, 6, 3);
        let flate = deflate::zlib_rs(&predicted, Framing::Zlib, 6);
        let parms = dictionary! { "Predictor" => 12, "Colors" => 3, "Columns" => 2 };
        let doc = Document::new();
        let dict = dictionary! { "Filter" => "FlateDecode", "DecodeParms" => parms };
        let c = chain(&doc, &dict).unwrap();
        assert_eq!(decode_all(&flate, &c, 1 << 20).unwrap(), rows);
        let (kept, parms) = decode(&flate, &c, 1, true, 1 << 20).unwrap();
        assert_eq!(kept, predicted);
        assert!(parms.is_some());
        let tiff = Predictor { predictor: 2, colors: 1, bpc: 8, columns: 4 };
        assert_eq!(tiff.undo(&[1, 1, 1, 1, 5, 0, 0, 0]).unwrap(), [1, 2, 3, 4, 5, 5, 5, 5]);
    }

    #[test]
    fn hostile_chains() {
        let doc = Document::new();
        let dict = dictionary! { "Filter" => 5 };
        assert!(chain(&doc, &dict).is_none());
        let dict = dictionary! { "Filter" => vec![Object::Name(b"AHx".to_vec()), Object::Name(b"DCTDecode".to_vec())] };
        let c = chain(&doc, &dict).unwrap();
        assert_eq!(c.generic_prefix(), 1);
        assert_eq!(decode_all(b"00>", &c, 10).unwrap_err(), DecodeError::Unsupported);
        assert!(unpredict_png(&[9, 1, 2], 2, 1).is_none());
        assert_eq!(unpredict_png(&[1, 1, 1, 1], 4, 1).unwrap(), [1, 2, 3]);
    }

    /// PNG-predicts `rows` with the given filter type on each row (cycling).
    fn predict_with(rows: &[u8], row_bytes: usize, bpp: usize, kinds: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for (y, cur) in rows.chunks(row_bytes).enumerate() {
            let kind = kinds[y % kinds.len()];
            out.push(kind);
            for (i, &x) in cur.iter().enumerate() {
                let up = |i: usize| if y == 0 { 0 } else { rows[(y - 1) * row_bytes + i] };
                let a = if i >= bpp { cur[i - bpp] } else { 0 };
                let c = if i >= bpp { up(i - bpp) } else { 0 };
                out.push(match kind {
                    0 => x,
                    1 => x.wrapping_sub(a),
                    2 => x.wrapping_sub(up(i)),
                    3 => x.wrapping_sub(((u16::from(a) + u16::from(up(i))) / 2) as u8),
                    _ => x.wrapping_sub(paeth(a, up(i), c)),
                });
            }
        }
        out
    }

    #[test]
    fn png_predictors_round_trip_and_stay_bounded() {
        let rows: Vec<u8> = (0..57u32).map(|i| (i * 37 % 251) as u8).collect();
        for kinds in [[0u8, 1, 2, 3, 4], [4, 3, 2, 1, 0], [2, 2, 2, 2, 2]] {
            let predicted = predict_with(&rows, 12, 3, &kinds);
            assert_eq!(unpredict_png(&predicted, 12, 3).unwrap(), rows, "{kinds:?}");
        }
        // A hostile `/Columns` claims rows of a gigabyte; memory must follow the data instead.
        let parms = dictionary! { "Predictor" => 12, "Colors" => 32, "BitsPerComponent" => 16, "Columns" => 1 << 24 };
        let p = Predictor::from_parms(Some(&parms));
        assert_eq!(p.undo(&[2, 7, 9]).unwrap(), [7, 9]);
    }

    #[test]
    fn external_file_keys_are_not_filters() {
        let doc = Document::new();
        let dict = dictionary! { "F" => "FlateDecode", "DP" => dictionary! { "Predictor" => 12 } };
        let c = chain(&doc, &dict).unwrap();
        assert!(c.is_empty());
    }
}
