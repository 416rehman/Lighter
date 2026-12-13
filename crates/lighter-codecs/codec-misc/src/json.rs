//! Exact JSON minification with a streaming RFC 8259 tokenizer.
//!
//! Only insignificant whitespace is removed: strings (with their escapes) and number lexemes are
//! copied byte for byte, member order and duplicate keys are untouched. Inputs of any size stream
//! through a fixed buffer. JSON Lines / concatenated values keep one `\n` between values.

use std::io::{self, Read, Write};

use lighter_plugin_sdk::common::Intensity;
use lighter_plugin_sdk::{CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig};

use crate::common::{
    DigestWrite, KIB, Output, Tracked, already_optimal, check_cancelled, from_io, note_target, open_input, skip_bom_ws,
};
use crate::deflate::read_full;

const CHUNK: usize = 256 * KIB as usize;
/// Nesting deeper than this is rejected; the bit stack costs one bit per level.
const MAX_DEPTH: u64 = 1 << 22;

/// JSON, GeoJSON, web manifests, source maps, JSON Lines.
#[derive(Debug, Default)]
pub struct JsonCodec;

impl CodecPlugin for JsonCodec {
    fn id(&self) -> &'static str {
        "json"
    }

    fn group_id(&self) -> &'static str {
        lighter_plugin_sdk::groups::MISC
    }

    fn display_name(&self) -> &'static str {
        "JSON"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["json", "geojson", "topojson", "webmanifest", "map", "jsonl", "ndjson", "jsonld", "har", "gltf"]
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

/// Plausibility only (no magic bytes): an object or array whose header tokenizes cleanly.
fn sniff(header: &[u8]) -> u8 {
    let start = skip_bom_ws(header);
    let confidence = match header.get(start) {
        Some(b'{') => 110,
        Some(b'[') => 90,
        _ => return 0,
    };
    let mut scanner = Minifier::new(io::sink(), false);
    match scanner.feed(header) {
        Ok(()) if scanner.significant > 1 => confidence,
        _ => 0,
    }
}

fn compress(input: &InputSource, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    let keep_bom = config.intensity() == Intensity::Lossless;
    let output = Output::new(input.scratch(), input.len())?;
    let mut minifier = Minifier::new(DigestWrite { inner: output, digest: Default::default() }, keep_bom);
    let mut reader = Tracked::new(open_input(input)?, sink, input.len(), 0, 90);
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = read_full(&mut reader, &mut buf)?;
        if n == 0 {
            break;
        }
        minifier.feed(&buf[..n]).map_err(JsonError::into_codec)?;
    }
    let writer = minifier.finish().map_err(JsonError::into_codec)?;
    let written = writer.digest.finish();
    let finished = writer.inner.finish()?;
    if finished.len() >= input.len() {
        return Err(already_optimal("JSON is already minified"));
    }

    // Verify: the result must tokenize as JSON and minify to itself.
    check_cancelled(sink)?;
    sink.progress(92);
    let mut check = Minifier::new(DigestWrite { inner: io::sink(), digest: Default::default() }, keep_bom);
    let mut reader = finished.reader()?;
    loop {
        let n = read_full(&mut reader, &mut buf)?;
        if n == 0 {
            break;
        }
        check.feed(&buf[..n]).map_err(|e| CodecError::Other(format!("minified JSON failed verification: {e}")))?;
    }
    let rewritten = check.finish().map_err(|e| CodecError::Other(format!("minified JSON failed verification: {e}")))?;
    if rewritten.digest.finish() != written {
        return Err(CodecError::Other("minified JSON failed verification: output is not stable".into()));
    }
    drop(reader);

    // And, independently of the tokenizer, it must be the input minus whitespace.
    check_cancelled(sink)?;
    sink.progress(96);
    let mut same = SameTokens::new(finished.reader()?);
    let mut reader = open_input(input)?;
    loop {
        let n = read_full(&mut reader, &mut buf)?;
        if n == 0 {
            break;
        }
        same.feed(&buf[..n])?;
    }
    same.finish()?;
    drop(reader);
    sink.progress(100);
    let len = finished.len();
    Ok(note_target(finished.into_meta(input.extension())?, config, len))
}

/// Checks the minifier without sharing its code: the output must equal the input except for
/// whitespace outside strings, which may be dropped, kept, or turned into the `\n` between
/// top-level values, and a leading BOM that may be dropped. Whitespace may never go from between
/// two number or literal characters, nor a `\n` appear inside a number or literal.
struct SameTokens<R> {
    out: R,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    started: bool,
    in_string: bool,
    escaped: bool,
    /// Last output byte matched, and whether input whitespace was dropped since.
    last: u8,
    gap: bool,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
}

fn verify_error(what: &str) -> CodecError {
    CodecError::Other(format!("minified JSON failed verification: {what}"))
}

impl<R: Read> SameTokens<R> {
    fn new(out: R) -> Self {
        Self {
            out,
            buf: vec![0; 64 * KIB as usize],
            pos: 0,
            len: 0,
            started: false,
            in_string: false,
            escaped: false,
            last: b'\n',
            gap: false,
        }
    }

    fn peek(&mut self) -> Result<Option<u8>, CodecError> {
        if self.pos == self.len {
            self.len = read_full(&mut self.out, &mut self.buf)?;
            self.pos = 0;
        }
        Ok(self.buf[..self.len].get(self.pos).copied())
    }

    fn feed(&mut self, mut chunk: &[u8]) -> Result<(), CodecError> {
        if !self.started {
            self.started = true;
            if chunk.starts_with(&[0xEF, 0xBB, 0xBF]) && self.peek()? != Some(0xEF) {
                chunk = &chunk[3..];
            }
        }
        for &b in chunk {
            loop {
                let next = self.peek()?;
                if self.in_string {
                    if next != Some(b) {
                        return Err(verify_error("a string changed"));
                    }
                    if self.escaped {
                        self.escaped = false;
                    } else if b == b'\\' {
                        self.escaped = true;
                    } else if b == b'"' {
                        self.in_string = false;
                    }
                } else if next == Some(b) {
                    if self.gap && is_word(self.last) && is_word(b) {
                        return Err(verify_error("two values were joined"));
                    }
                    self.in_string = b == b'"';
                } else if next == Some(b'\n') && !(is_word(self.last) && is_word(b) && !self.gap) {
                    // A line break between top-level values: in place of whitespace, or added.
                    self.pos += 1;
                    (self.last, self.gap) = (b'\n', false);
                    if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                        break;
                    }
                    continue;
                } else if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    self.gap = true;
                    break;
                } else {
                    return Err(verify_error("it differs from the input beyond whitespace"));
                }
                self.pos += 1;
                (self.last, self.gap) = (b, false);
                break;
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), CodecError> {
        if self.in_string || self.peek()?.is_some() {
            return Err(verify_error("it does not end where the input does"));
        }
        Ok(())
    }
}

/// A syntax error with its position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsonError {
    pub(crate) line: u64,
    pub(crate) column: u64,
    pub(crate) message: &'static str,
    io: Option<String>,
}

impl JsonError {
    fn into_codec(self) -> CodecError {
        match self.io {
            Some(message) => CodecError::Io(message),
            None => CodecError::Corrupt(self.to_string()),
        }
    }
}

impl std::fmt::Display for JsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.io {
            Some(message) => f.write_str(message),
            None => write!(f, "invalid JSON at line {}, column {}: {}", self.line, self.column, self.message),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Num {
    Minus,
    Zero,
    Int,
    Dot,
    Frac,
    Exp,
    ExpSign,
    ExpDigits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Start of input, before any value.
    Start,
    Value,
    ArrayFirst,
    ObjectFirst,
    Key,
    Colon,
    After,
    TopDone,
    Str,
    Escape,
    Hex(u8),
    Number(Num),
    Literal(u8, u8),
}

const LITERALS: [&[u8]; 3] = [b"true", b"false", b"null"];

/// Bytes that end the fast path inside a string: quote, backslash, controls, non-ASCII.
const fn string_stops() -> [bool; 256] {
    let mut table = [false; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = i < 0x20 || i == b'"' as usize || i == b'\\' as usize || i >= 0x80;
        i += 1;
    }
    table
}
static STRING_STOP: [bool; 256] = string_stops();

/// Streaming tokenizer and minifier. `feed` takes chunks of any size.
pub(crate) struct Minifier<W> {
    out: W,
    keep_bom: bool,
    state: State,
    in_key: bool,
    stack: Vec<u64>,
    depth: u64,
    /// UTF-8 continuation bytes still expected inside a string, and the allowed range of the next one.
    utf8_need: u8,
    utf8_lo: u8,
    utf8_hi: u8,
    offset: u64,
    line: u64,
    line_start: u64,
    values: u64,
    /// Whitespace after the last top-level value contained a line break.
    trailing_newline: bool,
    /// The last top-level value is a number or literal with nothing after it yet: `1true` or
    /// `1-2` is not two values.
    bare: bool,
    /// Non-whitespace bytes seen (sniffing needs more than a lone bracket).
    pub(crate) significant: u64,
    io_error: Option<io::Error>,
}

impl<W: Write> Minifier<W> {
    pub(crate) fn new(out: W, keep_bom: bool) -> Self {
        Self {
            out,
            keep_bom,
            state: State::Start,
            in_key: false,
            stack: Vec::new(),
            depth: 0,
            utf8_need: 0,
            utf8_lo: 0,
            utf8_hi: 0,
            offset: 0,
            line: 1,
            line_start: 0,
            values: 0,
            trailing_newline: false,
            bare: false,
            significant: 0,
            io_error: None,
        }
    }

    fn error(&self, at: usize, message: &'static str) -> JsonError {
        let offset = self.offset + at as u64;
        JsonError { line: self.line, column: offset.saturating_sub(self.line_start) + 1, message, io: None }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), JsonError> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.out.write_all(bytes).map_err(|e| {
            let error = JsonError { line: self.line, column: 0, message: "write failed", io: Some(e.to_string()) };
            self.io_error = Some(e);
            error
        })
    }

    fn push(&mut self, array: bool, at: usize) -> Result<(), JsonError> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error(at, "nesting is deeper than 4,194,304 levels"));
        }
        let (word, bit) = ((self.depth / 64) as usize, self.depth % 64);
        if word == self.stack.len() {
            self.stack.push(0);
        }
        if array {
            self.stack[word] |= 1 << bit;
        } else {
            self.stack[word] &= !(1 << bit);
        }
        self.depth += 1;
        Ok(())
    }

    fn top_is_array(&self) -> bool {
        let d = self.depth - 1;
        self.stack[(d / 64) as usize] >> (d % 64) & 1 == 1
    }

    fn value_done(&mut self) {
        self.state = if self.depth == 0 { State::TopDone } else { State::After };
    }

    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Result<(), JsonError> {
        let mut i = 0;
        if self.offset == 0 && self.state == State::Start && chunk.starts_with(&[0xEF, 0xBB, 0xBF]) {
            if self.keep_bom {
                self.write(&chunk[..3])?;
            }
            i = 3;
        } else if self.offset == 0 && (chunk.starts_with(&[0xFE, 0xFF]) || chunk.starts_with(&[0xFF, 0xFE])) {
            return Err(self.error(0, "UTF-16 JSON is not supported; JSON must be UTF-8 (RFC 8259)"));
        }
        // Start of the not-yet-written run of significant bytes in this chunk.
        let mut run = i;
        while i < chunk.len() {
            let b = chunk[i];
            match self.state {
                State::Str => {
                    let rest = &chunk[i..];
                    let skip = rest.iter().position(|&c| STRING_STOP[c as usize]).unwrap_or(rest.len());
                    if self.utf8_need > 0 && skip > 0 {
                        return Err(self.error(i, "invalid UTF-8 in string"));
                    }
                    i += skip;
                    if i == chunk.len() {
                        break;
                    }
                    let c = chunk[i];
                    if self.utf8_need > 0 {
                        if c < self.utf8_lo || c > self.utf8_hi {
                            return Err(self.error(i, "invalid UTF-8 in string"));
                        }
                        self.utf8_need -= 1;
                        (self.utf8_lo, self.utf8_hi) = (0x80, 0xBF);
                    } else if c >= 0x80 {
                        let (need, lo, hi) = match c {
                            0xC2..=0xDF => (1, 0x80, 0xBF),
                            0xE0 => (2, 0xA0, 0xBF),
                            0xE1..=0xEC | 0xEE..=0xEF => (2, 0x80, 0xBF),
                            0xED => (2, 0x80, 0x9F),
                            0xF0 => (3, 0x90, 0xBF),
                            0xF1..=0xF3 => (3, 0x80, 0xBF),
                            0xF4 => (3, 0x80, 0x8F),
                            _ => return Err(self.error(i, "invalid UTF-8 in string")),
                        };
                        (self.utf8_need, self.utf8_lo, self.utf8_hi) = (need, lo, hi);
                    } else if c == b'"' {
                        if self.in_key {
                            self.state = State::Colon;
                        } else {
                            self.value_done();
                        }
                    } else if c == b'\\' {
                        self.state = State::Escape;
                    } else {
                        return Err(self.error(i, "control character in string must be escaped"));
                    }
                    i += 1;
                    continue;
                }
                State::Escape => {
                    self.state = match b {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => State::Str,
                        b'u' => State::Hex(4),
                        _ => return Err(self.error(i, "invalid escape sequence")),
                    };
                    i += 1;
                    continue;
                }
                State::Hex(left) => {
                    if !b.is_ascii_hexdigit() {
                        return Err(self.error(i, "invalid \\u escape"));
                    }
                    self.state = if left == 1 { State::Str } else { State::Hex(left - 1) };
                    i += 1;
                    continue;
                }
                State::Number(num) => {
                    let next = match (num, b) {
                        (Num::Minus, b'0') => Some(Num::Zero),
                        (Num::Minus, b'1'..=b'9') => Some(Num::Int),
                        (Num::Minus, _) => return Err(self.error(i, "expected digit after '-'")),
                        (Num::Zero, b'0'..=b'9') => return Err(self.error(i, "numbers cannot have leading zeros")),
                        (Num::Zero | Num::Int, b'.') => Some(Num::Dot),
                        (Num::Zero | Num::Int | Num::Frac, b'e' | b'E') => Some(Num::Exp),
                        (Num::Int, b'0'..=b'9') => Some(Num::Int),
                        (Num::Dot, b'0'..=b'9') | (Num::Frac, b'0'..=b'9') => Some(Num::Frac),
                        (Num::Dot, _) => return Err(self.error(i, "expected digit after '.'")),
                        (Num::Exp, b'+' | b'-') => Some(Num::ExpSign),
                        (Num::Exp | Num::ExpSign | Num::ExpDigits, b'0'..=b'9') => Some(Num::ExpDigits),
                        (Num::Exp | Num::ExpSign, _) => return Err(self.error(i, "expected digit in exponent")),
                        _ => None,
                    };
                    match next {
                        Some(n) => {
                            self.state = State::Number(n);
                            i += 1;
                        }
                        // The number ended; this byte belongs to what follows it.
                        None => {
                            self.bare = self.depth == 0;
                            self.value_done();
                        }
                    }
                    continue;
                }
                State::Literal(which, pos) => {
                    let lit = LITERALS[which as usize];
                    if b != lit[pos as usize] {
                        return Err(self.error(i, "invalid literal (expected true, false or null)"));
                    }
                    if pos as usize + 1 == lit.len() {
                        self.bare = self.depth == 0;
                        self.value_done();
                    } else {
                        self.state = State::Literal(which, pos + 1);
                    }
                    i += 1;
                    continue;
                }
                _ => {}
            }

            // Structural states: whitespace is dropped here.
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.bare = false;
                if run < i {
                    self.write(&chunk[run..i])?;
                }
                if b == b'\n' {
                    self.line += 1;
                    self.line_start = self.offset + i as u64 + 1;
                    if self.state == State::TopDone {
                        self.trailing_newline = true;
                    }
                }
                i += 1;
                run = i;
                continue;
            }
            self.significant += 1;
            match self.state {
                State::Start | State::Value | State::TopDone | State::ArrayFirst => {
                    if self.state == State::ArrayFirst && b == b']' {
                        self.depth -= 1;
                        self.value_done();
                        i += 1;
                        continue;
                    }
                    if self.state == State::TopDone {
                        if self.bare {
                            return Err(self.error(i, "unexpected character after a top-level value"));
                        }
                        // Another top-level value (JSON Lines): separate it with one line break.
                        if run < i {
                            self.write(&chunk[run..i])?;
                        }
                        self.write(b"\n")?;
                        run = i;
                        self.trailing_newline = false;
                    }
                    if self.depth == 0 {
                        self.values += 1;
                    }
                    match b {
                        b'{' => {
                            self.push(false, i)?;
                            self.state = State::ObjectFirst;
                        }
                        b'[' => {
                            self.push(true, i)?;
                            self.state = State::ArrayFirst;
                        }
                        b'"' => {
                            self.in_key = false;
                            self.state = State::Str;
                        }
                        b'-' => self.state = State::Number(Num::Minus),
                        b'0' => self.state = State::Number(Num::Zero),
                        b'1'..=b'9' => self.state = State::Number(Num::Int),
                        b't' => self.state = State::Literal(0, 1),
                        b'f' => self.state = State::Literal(1, 1),
                        b'n' => self.state = State::Literal(2, 1),
                        b'/' => return Err(self.error(i, "comments are not allowed in JSON (this looks like JSONC)")),
                        _ => return Err(self.error(i, "expected a value")),
                    }
                }
                State::ObjectFirst | State::Key => {
                    if b == b'}' && self.state == State::ObjectFirst {
                        self.depth -= 1;
                        self.value_done();
                    } else if b == b'"' {
                        self.in_key = true;
                        self.state = State::Str;
                    } else if b == b'/' {
                        return Err(self.error(i, "comments are not allowed in JSON (this looks like JSONC)"));
                    } else {
                        return Err(
                            self.error(i, if b == b'}' { "trailing comma in object" } else { "expected a string key" })
                        );
                    }
                }
                State::Colon => {
                    if b != b':' {
                        return Err(self.error(i, "expected ':' after object key"));
                    }
                    self.state = State::Value;
                }
                State::After => {
                    let array = self.top_is_array();
                    match (b, array) {
                        (b',', true) => self.state = State::Value,
                        (b',', false) => self.state = State::Key,
                        (b']', true) | (b'}', false) => {
                            self.depth -= 1;
                            self.value_done();
                        }
                        (b'/', _) => {
                            return Err(self.error(i, "comments are not allowed in JSON (this looks like JSONC)"));
                        }
                        (_, true) => return Err(self.error(i, "expected ',' or ']' after array element")),
                        (_, false) => return Err(self.error(i, "expected ',' or '}' after object member")),
                    }
                }
                _ => unreachable_state(),
            }
            i += 1;
        }
        if run < chunk.len() && !matches!(self.state, State::Start) {
            self.write(&chunk[run..])?;
        } else if run < chunk.len() {
            // Only whitespace was pending before the first value; nothing significant to write.
        }
        self.offset += chunk.len() as u64;
        Ok(())
    }

    /// Completes the document and returns the writer.
    pub(crate) fn finish(mut self) -> Result<W, JsonError> {
        let at_end = 0usize;
        match self.state {
            State::Number(Num::Zero | Num::Int | Num::Frac | Num::ExpDigits) if self.depth == 0 => {
                self.state = State::TopDone;
            }
            _ => {}
        }
        match self.state {
            State::TopDone => {}
            State::Start => return Err(self.error(at_end, "no JSON value")),
            State::Str | State::Escape | State::Hex(_) => return Err(self.error(at_end, "unterminated string")),
            _ => return Err(self.error(at_end, "unexpected end of input")),
        }
        if self.values > 1 && self.trailing_newline {
            self.write(b"\n")?;
        }
        self.out.flush().map_err(|e| JsonError {
            line: 0,
            column: 0,
            message: "flush failed",
            io: Some(e.to_string()),
        })?;
        if let Some(e) = self.io_error.take() {
            return Err(JsonError { line: 0, column: 0, message: "write failed", io: Some(from_io(e).to_string()) });
        }
        Ok(self.out)
    }
}

/// States handled before the structural `match` never reach it.
#[cold]
fn unreachable_state() -> ! {
    unreachable!("string, number and literal states are consumed before structural dispatch")
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::{NullSink, OutputData, ParamValue};

    fn minify(input: &[u8]) -> Result<Vec<u8>, JsonError> {
        let mut m = Minifier::new(Vec::new(), false);
        m.feed(input)?;
        m.finish()
    }

    fn minify_chunked(input: &[u8], chunk: usize) -> Result<Vec<u8>, JsonError> {
        let mut m = Minifier::new(Vec::new(), false);
        for part in input.chunks(chunk) {
            m.feed(part)?;
        }
        m.finish()
    }

    #[test]
    fn keeps_lexemes_byte_for_byte() {
        let input = r#"{ "a" : [ 1 , -0.50e+010 , 123456789012345678901234567890 ] ,
            "b\u00e9\n" : "x \" \\ \/ \ud83d\ude00 café 名前" , "a" : true , "n":null,"f" : false }"#
            .as_bytes();
        let expected = r#"{"a":[1,-0.50e+010,123456789012345678901234567890],"b\u00e9\n":"x \" \\ \/ \ud83d\ude00 café 名前","a":true,"n":null,"f":false}"#.as_bytes();
        assert_eq!(minify(input).unwrap(), expected.to_vec());
        for chunk in [1, 2, 3, 7, 64] {
            assert_eq!(minify_chunked(input, chunk).unwrap(), expected.to_vec(), "chunk {chunk}");
        }
    }

    #[test]
    fn rejects_invalid_json() {
        for bad in [
            &b"{\"a\":1,}"[..],
            b"[1,]",
            b"[01]",
            b"[1.]",
            b"[1e]",
            b"[-]",
            b"{\"a\" 1}",
            b"{a:1}",
            b"[tru]",
            b"[\"\x01\"]",
            b"[\"\\x\"]",
            b"[\"\\u12G4\"]",
            b"[\"\xC3\x28\"]",
            b"[\"\xED\xA0\x80\"]",
            b"[1",
            b"\"open",
            b"",
            b"   ",
            b"[1]]",
            b"{\"a\":1} x",
            b"// comment\n{}",
            b"1true",
            b"1-2",
            b"null1",
            b"true\"s\"",
        ] {
            assert!(minify(bad).is_err(), "accepted {:?}", String::from_utf8_lossy(bad));
        }
        let err = minify(b"{\n  \"a\": 1,\n  }").unwrap_err();
        assert_eq!((err.line, err.column), (3, 3));
        assert!(minify(b"{\"a\":1 /* c */}").unwrap_err().message.contains("JSONC"));
    }

    #[test]
    fn json_lines_and_scalars() {
        assert_eq!(minify(b"{\"a\": 1}\n{\"b\": [2, 3]}\n").unwrap(), b"{\"a\":1}\n{\"b\":[2,3]}\n");
        assert_eq!(minify(b"  42  ").unwrap(), b"42");
        assert_eq!(minify(b"1 2").unwrap(), b"1\n2");
        assert_eq!(minify(b"{}[]\"s\"1").unwrap(), b"{}\n[]\n\"s\"\n1", "self-delimiting values may touch");
        for chunk in [1, 2] {
            assert!(minify_chunked(b"12 true1", chunk).is_err());
        }
        assert_eq!(minify(b"[]").unwrap(), b"[]");
        assert_eq!(minify(b"{ }").unwrap(), b"{}");
    }

    #[test]
    fn bom_and_utf16() {
        assert_eq!(minify(b"\xEF\xBB\xBF { }").unwrap(), b"{}");
        let mut keep = Minifier::new(Vec::new(), true);
        keep.feed(b"\xEF\xBB\xBF { }").unwrap();
        assert_eq!(keep.finish().unwrap(), b"\xEF\xBB\xBF{}");
        assert!(minify(b"\xFF\xFE{\0}\0").is_err());
    }

    #[test]
    fn deep_nesting_is_iterative() {
        let depth = 200_000;
        let mut doc = vec![b'['; depth];
        doc.extend(std::iter::repeat_n(b']', depth));
        assert_eq!(minify(&doc).unwrap(), doc);
    }

    #[test]
    fn sniff_plausibility() {
        assert_eq!(sniff(b"{\"type\": \"FeatureCollection\"}"), 110);
        assert_eq!(sniff(b"\xEF\xBB\xBF\n[1, 2"), 90);
        assert_eq!(sniff(b"{ let x = 1 }"), 0);
        assert_eq!(sniff(b"[[x]]"), 0);
        assert_eq!(sniff(b"hello"), 0);
        assert_eq!(sniff(b"{"), 0);
        assert!(sniff(b"{\"version\":3,\"sources\":[\"a.ts\"],\"mappings\":\"AAAA") > 0);
    }

    #[test]
    fn codec_minifies_verifies_and_never_grows() {
        let dir = tempfile::tempdir().unwrap();
        let doc = b"{\n  \"name\": \"lighter\",\n  \"values\": [1, 2, 3]\n}\n".to_vec();
        let input = InputSource::from_bytes("a.json", doc, dir.path());
        let out = JsonCodec.compress(&input, &ResolvedConfig::new(), &NullSink).unwrap();
        assert_eq!(out.data, OutputData::Bytes(b"{\"name\":\"lighter\",\"values\":[1,2,3]}".to_vec()));

        let minified = InputSource::from_bytes("b.json", b"{\"a\":1}".to_vec(), dir.path());
        let err = JsonCodec.compress(&minified, &ResolvedConfig::new(), &NullSink).unwrap_err();
        assert!(matches!(err, CodecError::AlreadyOptimal(ref m) if m.contains("minified")), "{err:?}");

        let broken = InputSource::from_bytes("c.json", b"{\"a\": }".to_vec(), dir.path());
        assert!(matches!(JsonCodec.compress(&broken, &ResolvedConfig::new(), &NullSink), Err(CodecError::Corrupt(_))));

        let lossless = ResolvedConfig::new().with("intensity", ParamValue::Enum(0));
        let bom = InputSource::from_bytes("d.json", b"\xEF\xBB\xBF{ \"a\" : 1 }".to_vec(), dir.path());
        let out = JsonCodec.compress(&bom, &lossless, &NullSink).unwrap();
        assert_eq!(out.data, OutputData::Bytes(b"\xEF\xBB\xBF{\"a\":1}".to_vec()));
    }

    fn same_tokens(input: &[u8], output: &[u8]) -> bool {
        let mut check = SameTokens::new(output);
        input.chunks(3).try_for_each(|part| check.feed(part)).and_then(|()| check.finish()).is_ok()
    }

    #[test]
    fn independent_check_allows_only_whitespace_changes() {
        for (input, output) in [
            (&b"{ \"a b\" : [1, 2.5e3, true] }"[..], &b"{\"a b\":[1,2.5e3,true]}"[..]),
            (b"1 2\n", b"1\n2\n"),
            (b"{}{} [] \"s\"\t\r\n", b"{}\n{}\n[]\n\"s\"\n"),
            (b"\xEF\xBB\xBF [ ]", b"[]"),
            (b"\xEF\xBB\xBF [ ]", b"\xEF\xBB\xBF[]"),
            (b"[\"esc \\\" x\"]", b"[\"esc \\\" x\"]"),
        ] {
            assert!(same_tokens(input, output), "{:?}", String::from_utf8_lossy(output));
        }
        for (input, output) in [
            (&b"1 2"[..], &b"12"[..]),
            (b"12", b"1\n2"),
            (b"[\"a b\"]", b"[\"ab\"]"),
            (b"[\"a\\\" b\"]", b"[\"a\\\"b\"]"),
            (b"[1, 2]", b"[1,3]"),
            (b"[1]", b"[1]\n0"),
            (b"[1] ", b"[1"),
            (b"[\"x\"]", b"[\"x\"]\n"),
        ] {
            assert!(!same_tokens(input, output), "{:?}", String::from_utf8_lossy(output));
        }
    }

    #[test]
    fn path_input_streams() {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = b"[\n".to_vec();
        let row = b"  {\"id\": 123456, \"name\": \"row\", \"tags\": [\"a\", \"b\"], \"ok\": true},\n";
        while doc.len() < 3 * 1024 * 1024 {
            doc.extend_from_slice(row);
        }
        doc.extend_from_slice(b"  null\n]\n");
        let path = dir.path().join("big.json");
        std::fs::write(&path, &doc).unwrap();
        let input = InputSource::from_path(&path, dir.path()).unwrap();
        let out = JsonCodec.compress(&input, &ResolvedConfig::new(), &NullSink).unwrap();
        let bytes = match out.data {
            OutputData::Bytes(b) => b,
            OutputData::File(p) => std::fs::read(p).unwrap(),
        };
        let expected: Vec<u8> = minify(&doc).unwrap();
        assert_eq!(bytes, expected);
        assert!(bytes.len() < doc.len() * 9 / 10);
    }

    #[test]
    fn cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let doc = vec![b' '; 9 * 1024 * 1024];
        let input = InputSource::from_bytes("a.json", doc, dir.path());
        let sink = crate::common::testing::cancelled_sink();
        assert_eq!(JsonCodec.compress(&input, &ResolvedConfig::new(), &sink).unwrap_err(), CodecError::Cancelled);
    }
}
