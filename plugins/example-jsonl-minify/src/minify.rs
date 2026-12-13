//! Lossless JSON Lines minification.
//!
//! Every line must hold one JSON value. Whitespace outside strings is removed; strings and
//! number lexemes are copied byte for byte, so `1.0e+10`, `-0` and `"é"` stay exactly as
//! written. The output is never longer than the input, so the work happens in place in the
//! input buffer: no second copy of a file that may be hundreds of megabytes.
//!
//! One pass does everything: lines end where the parser meets a newline, and UTF-8 is checked
//! only inside strings, because any other non-ASCII byte is already a syntax error.

use std::fmt;

/// Header length the host passes to `sniff`.
const SNIFF_LEN: usize = 4096;
const BOM: &[u8] = b"\xEF\xBB\xBF";
const PROGRESS_STEP: usize = 8 << 20;

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub drop_empty_lines: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub records: u64,
    pub empty_lines_dropped: u64,
    pub crlf_converted: u64,
    pub bom_removed: bool,
}

impl Stats {
    pub fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        match self.empty_lines_dropped {
            0 => {}
            1 => notes.push("dropped 1 empty line".to_owned()),
            n => notes.push(format!("dropped {n} empty lines")),
        }
        if self.crlf_converted > 0 {
            notes.push("converted CRLF line endings to LF".to_owned());
        }
        if self.bom_removed {
            notes.push("removed the UTF-8 byte order mark".to_owned());
        }
        notes
    }
}

/// Where the input stops being JSON Lines. Columns count bytes, like most JSON tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub line: u64,
    pub column: u64,
    pub message: &'static str,
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}, column {}: {}", self.line, self.column, self.message)
    }
}

/// Minifies `buf` in place. `progress` receives 0-100 every few megabytes.
pub fn minify(buf: &mut Vec<u8>, options: Options, mut progress: impl FnMut(u8)) -> Result<Stats, SyntaxError> {
    let mut stats = Stats::default();
    let mut r = 0;
    if buf.starts_with(BOM) {
        r = BOM.len();
        stats.bom_removed = true;
    }
    let len = buf.len();
    let mut w = 0;
    let mut line = 0u64;
    let mut stack = Vec::new();
    let mut next_report = PROGRESS_STEP;
    while r < len {
        line += 1;
        let end = minify_line(buf, r, &mut w, &mut stack).map_err(|(at, message)| SyntaxError {
            line,
            column: (at - r + 1) as u64,
            message,
        })?;
        let has_newline = end.at < len;
        stats.crlf_converted += u64::from(end.crlf);
        if end.record {
            stats.records += 1;
        }
        if has_newline && (end.record || !options.drop_empty_lines) {
            emit(buf, &mut w, b'\n');
        } else if has_newline {
            stats.empty_lines_dropped += 1;
        }
        r = if has_newline { end.at + 1 } else { len };
        if r >= next_report {
            progress((r as u64 * 100 / len as u64) as u8);
            next_report = r + PROGRESS_STEP;
        }
    }
    buf.truncate(w);
    Ok(stats)
}

/// Confidence that `header` starts a JSON Lines file: complete lines must each be one JSON
/// object or array. Two or more such lines is the strongest text signal (120); a single record
/// could equally be a plain JSON file, so it scores low and a JSON codec wins it.
pub fn sniff(mut header: Vec<u8>) -> u8 {
    let start = if header.starts_with(BOM) { BOM.len() } else { 0 };
    // A full header was cut by the host, so text after its last newline may be partial.
    let full = header.len() >= SNIFF_LEN;
    let complete =
        if full { header.iter().rposition(|&b| b == b'\n').map_or(start, |i| i + 1).max(start) } else { header.len() };
    let tail = &header[complete..];
    let tail_record = starts_container(tail);
    let tail_blank = tail.iter().all(|&b| is_space(b));
    header.truncate(complete);

    let mut stack = Vec::new();
    let mut records = 0u32;
    let mut r = start;
    while r < complete {
        if !matches!(header[r..].iter().find(|&&b| !is_space(b)), Some(b'{' | b'[' | b'\n') | None) {
            return 0;
        }
        // The header is a private copy, so the line may be minified over itself.
        let mut w = r;
        let Ok(end) = minify_line(&mut header, r, &mut w, &mut stack) else { return 0 };
        records += u32::from(end.record);
        r = end.at + 1;
    }

    match records {
        0 if full && complete == start && tail_record => 30,
        0 => 0,
        1 if full && tail_record => 100,
        1 if tail_blank => 40,
        _ if records >= 2 && (tail_record || tail_blank) => 120,
        _ => 0,
    }
}

fn starts_container(line: &[u8]) -> bool {
    matches!(line.iter().find(|&&b| !is_space(b)), Some(b'{' | b'['))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Value,
    /// Right after `[`: a value or `]`.
    ValueOrClose,
    /// Right after `{`: a key or `}`.
    KeyOrClose,
    Key,
    Colon,
    CommaOrClose,
    End,
}

/// How a line ended.
struct LineEnd {
    /// Index of the `\n`, or the buffer length for a last line without one.
    at: usize,
    /// The line held a value; otherwise it was blank.
    record: bool,
    /// A `\r` came right before the `\n`.
    crlf: bool,
}

type LineResult<T> = Result<T, (usize, &'static str)>;

/// Minifies the line starting at `start` to `buf[*w..]`, up to the next `\n` or the end of
/// `buf`. Writes never overtake reads (every byte written was read first), so writing into the
/// same buffer is safe.
fn minify_line(buf: &mut [u8], start: usize, w: &mut usize, stack: &mut Vec<u8>) -> LineResult<LineEnd> {
    stack.clear();
    let len = buf.len();
    let mut i = start;
    let mut state = Expect::Value;
    loop {
        while i < len && is_space(buf[i]) {
            i += 1;
        }
        if i == len || buf[i] == b'\n' {
            let crlf = i < len && i > start && buf[i - 1] == b'\r';
            return match state {
                Expect::End => Ok(LineEnd { at: i, record: true, crlf }),
                // `Value` with nothing open only happens before the first token.
                Expect::Value if stack.is_empty() => Ok(LineEnd { at: i, record: false, crlf }),
                _ => Err((i - usize::from(crlf), "unexpected end of line")),
            };
        }
        let b = buf[i];
        state = match state {
            Expect::ValueOrClose if b == b']' => {
                stack.pop();
                emit(buf, w, b);
                i += 1;
                after_value(stack)
            }
            Expect::Value | Expect::ValueOrClose => match b {
                b'{' | b'[' => {
                    stack.push(b);
                    emit(buf, w, b);
                    i += 1;
                    if b == b'{' { Expect::KeyOrClose } else { Expect::ValueOrClose }
                }
                b'"' => {
                    i = string(buf, i, w)?;
                    after_value(stack)
                }
                b'-' | b'0'..=b'9' => {
                    i = number(buf, i, w)?;
                    after_value(stack)
                }
                b't' => {
                    i = literal(buf, i, w, b"true")?;
                    after_value(stack)
                }
                b'f' => {
                    i = literal(buf, i, w, b"false")?;
                    after_value(stack)
                }
                b'n' => {
                    i = literal(buf, i, w, b"null")?;
                    after_value(stack)
                }
                _ => return Err((i, "expected a JSON value")),
            },
            Expect::KeyOrClose if b == b'}' => {
                stack.pop();
                emit(buf, w, b);
                i += 1;
                after_value(stack)
            }
            Expect::KeyOrClose | Expect::Key => {
                if b != b'"' {
                    return Err((i, "expected a string key"));
                }
                i = string(buf, i, w)?;
                Expect::Colon
            }
            Expect::Colon => {
                if b != b':' {
                    return Err((i, "expected ':'"));
                }
                emit(buf, w, b);
                i += 1;
                Expect::Value
            }
            Expect::CommaOrClose => {
                let in_object = stack.last() == Some(&b'{');
                match (b, in_object) {
                    (b',', _) => {
                        emit(buf, w, b);
                        i += 1;
                        if in_object { Expect::Key } else { Expect::Value }
                    }
                    (b'}', true) | (b']', false) => {
                        stack.pop();
                        emit(buf, w, b);
                        i += 1;
                        after_value(stack)
                    }
                    (_, true) => return Err((i, "expected ',' or '}'")),
                    (_, false) => return Err((i, "expected ',' or ']'")),
                }
            }
            Expect::End => return Err((i, "unexpected data after the JSON value; each line holds one value")),
        };
    }
}

fn after_value(stack: &[u8]) -> Expect {
    if stack.is_empty() { Expect::End } else { Expect::CommaOrClose }
}

/// JSON whitespace other than the line feed, which ends a record.
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r')
}

fn emit(buf: &mut [u8], w: &mut usize, b: u8) {
    buf[*w] = b;
    *w += 1;
}

/// Copies `buf[start..to]` to the write position.
fn copy(buf: &mut [u8], start: usize, to: usize, w: &mut usize) {
    if *w != start {
        buf.copy_within(start..to, *w);
    }
    *w += to - start;
}

/// A string token starting at the quote at `start`, copied verbatim. Returns the index after it.
fn string(buf: &mut [u8], start: usize, w: &mut usize) -> LineResult<usize> {
    let len = buf.len();
    let mut i = start + 1;
    let mut non_ascii = false;
    loop {
        let (at, high) = find_string_special(buf, i);
        i = at;
        non_ascii |= high;
        let Some(&b) = buf.get(i) else { return Err((len, "unterminated string")) };
        match b {
            b'"' => break,
            b'\\' => match buf.get(i + 1) {
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => i += 2,
                Some(b'u') if buf.get(i + 2..i + 6).is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) => i += 6,
                _ => return Err((i, "invalid escape sequence")),
            },
            // A string still open at the end of its line.
            b'\n' => return Err((i, "unterminated string")),
            b'\r' if matches!(buf.get(i + 1), Some(b'\n') | None) => return Err((i, "unterminated string")),
            _ => return Err((i, "control character in string; escape it")),
        }
    }
    if non_ascii && let Err(e) = std::str::from_utf8(&buf[start + 1..i]) {
        return Err((start + 1 + e.valid_up_to(), "invalid UTF-8"));
    }
    copy(buf, start, i + 1, w);
    Ok(i + 1)
}

/// Index of the first `"`, `\` or control byte at or after `i` (or `buf.len()`), and whether a
/// byte >= 0x80 came before it, so pure-ASCII strings skip UTF-8 validation. Scans eight bytes
/// per step: strings are most of a typical JSON Lines file.
fn find_string_special(buf: &[u8], mut i: usize) -> (usize, bool) {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    // `x - n*ONES & !x & HIGHS` flags bytes below `n`; the lowest flag is always a real match
    // (borrows only spread upward), which is the one we need.
    let below = |x: u64, n: u8| x.wrapping_sub(ONES * u64::from(n)) & !x & HIGHS;
    let mut seen = 0u64;
    while let Some(chunk) = buf.get(i..i + 8) {
        let Ok(word) = <[u8; 8]>::try_from(chunk) else { break };
        let x = u64::from_le_bytes(word);
        let found = below(x ^ (ONES * u64::from(b'"')), 1) | below(x ^ (ONES * u64::from(b'\\')), 1) | below(x, 0x20);
        if found != 0 {
            let offset = found.trailing_zeros() / 8;
            let before = (1u64 << (offset * 8)) - 1;
            return (i + offset as usize, (seen | x & before) & HIGHS != 0);
        }
        seen |= x;
        i += 8;
    }
    let mut non_ascii = seen & HIGHS != 0;
    while let Some(&b) = buf.get(i) {
        if matches!(b, b'"' | b'\\' | 0..=0x1f) {
            break;
        }
        non_ascii |= b >= 0x80;
        i += 1;
    }
    (i, non_ascii)
}

/// A number token per RFC 8259, copied verbatim. Returns the index after it.
fn number(buf: &mut [u8], start: usize, w: &mut usize) -> LineResult<usize> {
    let len = buf.len();
    let digits = |buf: &[u8], mut i: usize| {
        while i < len && buf[i].is_ascii_digit() {
            i += 1;
        }
        i
    };
    let mut i = start;
    if buf[i] == b'-' {
        i += 1;
    }
    match buf.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i = digits(buf, i + 1),
        _ => return Err((i, "invalid number")),
    }
    if buf.get(i) == Some(&b'.') {
        let first = i + 1;
        i = digits(buf, first);
        if i == first {
            return Err((i, "expected a digit after the decimal point"));
        }
    }
    if matches!(buf.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(buf.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let first = i;
        i = digits(buf, first);
        if i == first {
            return Err((i, "expected a digit in the exponent"));
        }
    }
    copy(buf, start, i, w);
    Ok(i)
}

fn literal(buf: &mut [u8], start: usize, w: &mut usize, word: &[u8]) -> LineResult<usize> {
    if buf.get(start..start + word.len()) != Some(word) {
        return Err((start, "invalid literal; expected true, false or null"));
    }
    copy(buf, start, start + word.len(), w);
    Ok(start + word.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(input: &str, drop_empty_lines: bool) -> Result<(String, Stats), SyntaxError> {
        let mut buf = input.as_bytes().to_vec();
        let stats = minify(&mut buf, Options { drop_empty_lines }, |_| {})?;
        Ok((String::from_utf8(buf).unwrap(), stats))
    }

    #[test]
    fn removes_insignificant_whitespace_only() {
        let input = concat!(
            "{ \"name\" : \"Ada  Lovelace\", \"tags\" : [ \"a\" , \"b c\" ] , \"n\" : 1.0e+10 }\n",
            "  [ -0 , 0.50 , 1E5, true , false , null , { } , [ ] ]  \n",
            "{\"esc\" : \"q\\\" \\\\ \\/ \\u00e9 \\n\", \"emoji\": \"\u{1F600}\", \"nested\": {\"a\": [{\"b\": {}}]}}\n",
            "\"just a string\"\n",
            "42"
        );
        let (out, stats) = run(input, true).unwrap();
        assert_eq!(
            out,
            concat!(
                "{\"name\":\"Ada  Lovelace\",\"tags\":[\"a\",\"b c\"],\"n\":1.0e+10}\n",
                "[-0,0.50,1E5,true,false,null,{},[]]\n",
                "{\"esc\":\"q\\\" \\\\ \\/ \\u00e9 \\n\",\"emoji\":\"\u{1F600}\",\"nested\":{\"a\":[{\"b\":{}}]}}\n",
                "\"just a string\"\n",
                "42"
            )
        );
        assert_eq!(stats.records, 5);
    }

    #[test]
    fn empty_lines_crlf_and_bom() {
        let input = "\u{FEFF}{\"a\": 1}\r\n\r\n   \n{\"b\": 2}\r\n";
        let (out, stats) = run(input, true).unwrap();
        assert_eq!(out, "{\"a\":1}\n{\"b\":2}\n");
        assert_eq!(stats, Stats { records: 2, empty_lines_dropped: 2, crlf_converted: 3, bom_removed: true });
        assert_eq!(
            stats.notes(),
            ["dropped 2 empty lines", "converted CRLF line endings to LF", "removed the UTF-8 byte order mark"]
        );

        let (kept, stats) = run(input, false).unwrap();
        assert_eq!(kept, "{\"a\":1}\n\n\n{\"b\":2}\n");
        assert_eq!(stats.empty_lines_dropped, 0);
    }

    #[test]
    fn already_minified_input_is_unchanged() {
        let input = "{\"a\":[1,2,{\"b\":null}]}\n{\"c\":\"d\"}\n";
        assert_eq!(run(input, true).unwrap().0, input);
        assert_eq!(run("", true).unwrap().0, "");
        assert_eq!(run("\n\n", false).unwrap().0, "\n\n");
    }

    #[test]
    fn reports_line_and_column() {
        let cases = [
            ("{\"a\":1}\n{\"a\" 1}\n", 2, 6, "expected ':'"),
            ("{\"a\":1,}", 1, 8, "expected a string key"),
            ("[1 2]", 1, 4, "expected ',' or ']'"),
            ("{\"a\":1]", 1, 7, "expected ',' or '}'"),
            ("{\"a\":01}", 1, 7, "expected ',' or '}'"),
            ("{\"a\":1.}", 1, 8, "expected a digit after the decimal point"),
            ("{\"a\":1e}", 1, 8, "expected a digit in the exponent"),
            ("{\"a\":-}", 1, 7, "invalid number"),
            ("{\"a\":tru}", 1, 6, "invalid literal; expected true, false or null"),
            ("{\"a\":\"x\ty\"}", 1, 8, "control character in string; escape it"),
            ("{\"a\":\"\\x\"}", 1, 7, "invalid escape sequence"),
            ("{\"a\":\"\\u12g4\"}", 1, 7, "invalid escape sequence"),
            ("{\"a\":\"abc", 1, 10, "unterminated string"),
            ("{\"a\":[1,2", 1, 10, "unexpected end of line"),
            ("{} {}", 1, 4, "unexpected data after the JSON value; each line holds one value"),
            ("{}\n\n@", 3, 1, "expected a JSON value"),
        ];
        for (input, line, column, message) in cases {
            let err = run(input, true).unwrap_err();
            assert_eq!(err, SyntaxError { line, column, message }, "input {input:?}");
        }
        let mut bad = b"{\"a\":\"\xff\"}".to_vec();
        let err = minify(&mut bad, Options { drop_empty_lines: true }, |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "line 1, column 7: invalid UTF-8");
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let deep = "[".repeat(200_000) + &"]".repeat(200_000);
        assert_eq!(run(&deep, true).unwrap().0, deep);
        assert!(run(&"[".repeat(100_000), true).is_err());
        for input in ["\\", "\"\\u", "\"\\u00", "-", "1e+", "{\"", "{\"a\"", "{\"a\":", "\u{FEFF}"] {
            let _ = run(input, true);
        }
        let mut garbage: Vec<u8> = (0..20_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let _ = minify(&mut garbage, Options { drop_empty_lines: false }, |_| {});
    }

    #[test]
    fn progress_is_reported_for_large_inputs() {
        let line = "{ \"k\" : [ 1 , 2 , 3 ] }\n";
        let mut buf = line.repeat((20 << 20) / line.len()).into_bytes();
        let mut seen = Vec::new();
        minify(&mut buf, Options { drop_empty_lines: true }, |p| seen.push(p)).unwrap();
        assert!(seen.len() >= 2 && seen.windows(2).all(|w| w[0] <= w[1]) && *seen.last().unwrap() <= 100);
    }

    #[test]
    fn sniff_scores() {
        let sniff = |s: &str| super::sniff(s.as_bytes().to_vec());
        let cut = |s: String| super::sniff(s.into_bytes()[..SNIFF_LEN].to_vec());
        assert_eq!(sniff("{\"a\":1}\n{\"b\":2}\n"), 120);
        assert_eq!(sniff("\u{FEFF}{\"a\":1}\r\n\r\n[1,2]"), 120);
        assert_eq!(cut("{\"ab\":1}\n".repeat(600)), 120);
        assert_eq!(cut(format!("{{\"a\":1}}\n{{\"b\":\"{}", "x".repeat(SNIFF_LEN))), 100);
        assert_eq!(sniff("{\"a\":1}\n"), 40);
        assert_eq!(sniff("{\"a\":1}"), 40);
        assert_eq!(cut(format!("{{\"a\":\"{}", "x".repeat(SNIFF_LEN))), 30);
        assert_eq!(sniff("{\n  \"a\": 1\n}\n"), 0);
        assert_eq!(sniff("{\"a\":1}\n{\"b\":"), 0);
        assert_eq!(sniff("1\n2\n3\n"), 0);
        assert_eq!(sniff("{\"a\":1}\n# comment\n"), 0);
        assert_eq!(sniff("{\"a\":1}\n{\"b\":2}\nnot json"), 0);
        assert_eq!(sniff("PK\u{3}\u{4}"), 0);
        assert_eq!(sniff(""), 0);
        assert_eq!(super::sniff(b"{\"a\":\"\xff\"}\n{}\n".to_vec()), 0);
    }
    #[test]
    fn string_scanning_finds_every_special_byte_at_every_offset() {
        for prefix in 0..20 {
            let pad = "a".repeat(prefix);
            for (body, expected) in [
                (format!("{pad}\\\"x"), Ok(())),
                (format!("{pad}\\\\"), Ok(())),
                (format!("{pad}\u{e9}\u{1F600}z"), Ok(())),
                (format!("{pad}\u{1}"), Err("control character in string; escape it")),
                (format!("{pad}\\q"), Err("invalid escape sequence")),
            ] {
                let input = format!("[\"{body}\",\"{pad}\"]");
                let result = run(&input, true);
                match expected {
                    Ok(()) => assert_eq!(result.unwrap().0, input, "prefix {prefix}"),
                    Err(message) => {
                        let err = result.unwrap_err();
                        assert_eq!((err.column, err.message), (prefix as u64 + 3, message), "prefix {prefix}");
                    }
                }
            }
            let mut bad = format!("[\"{pad}").into_bytes();
            bad.extend_from_slice(b"\xC3(\"]");
            let err = minify(&mut bad, Options { drop_empty_lines: true }, |_| {}).unwrap_err();
            assert_eq!((err.column, err.message), (prefix as u64 + 3, "invalid UTF-8"), "prefix {prefix}");
        }
    }

    #[test]
    fn invalid_utf8_is_found_around_escapes_and_word_boundaries() {
        let template = b"abcdefghij\\tklmopqrsuvw\\\"xyz0123456\xc3\xa9789";
        let escaped = |i: usize| template[i] == b'\\' || (i > 0 && template[i - 1] == b'\\');
        for at in (0..template.len()).filter(|&i| !escaped(i) && template[i] < 0x80) {
            let mut input = b"[\"".to_vec();
            input.extend_from_slice(template);
            input[2 + at] = 0xff;
            input.extend_from_slice(b"\"]");
            let err = minify(&mut input, Options { drop_empty_lines: true }, |_| {}).unwrap_err();
            assert_eq!((err.column, err.message), (at as u64 + 3, "invalid UTF-8"), "byte {at}");
        }
    }

    #[test]
    fn strings_cut_by_a_line_end_are_unterminated() {
        for (input, column) in [("{\"a\":\"x\n\"}", 8), ("{\"a\":\"x\r\n\"}", 8), ("[\"x\r", 4)] {
            let err = run(input, true).unwrap_err();
            assert_eq!((err.line, err.column, err.message), (1, column, "unterminated string"), "{input:?}");
        }
        assert_eq!(run("[\"a\rb\"]", true).unwrap_err().message, "control character in string; escape it");
    }

    /// Tiny deterministic generator, so the test needs no dependencies.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// A random JSON value written twice: with random insignificant whitespace and minified.
    fn value(rng: &mut Rng, depth: u32, loose: &mut String, tight: &mut String) {
        let space = |rng: &mut Rng, out: &mut String| {
            for _ in 0..rng.next(3) {
                out.push([' ', '\t', '\r'][rng.next(3) as usize]);
            }
        };
        space(rng, loose);
        let kind = if depth > 4 { rng.next(4) } else { rng.next(6) };
        let token = match kind {
            0 => ["true", "false", "null"][rng.next(3) as usize].to_owned(),
            1 => ["0", "-0", "12.50", "1e+10", "-3.25E-7", "42"][rng.next(6) as usize].to_owned(),
            2 | 3 => {
                let pieces = ["plain", " spaced  out ", "\\\"", "\\\\", "\\u00e9", "\u{e9}", "\u{1F600}", "\\n", "x"];
                let text: String = (0..rng.next(12)).map(|_| pieces[rng.next(pieces.len() as u64) as usize]).collect();
                format!("\"{text}\"")
            }
            4 => {
                loose.push('[');
                tight.push('[');
                for n in 0..rng.next(4) {
                    if n > 0 {
                        space(rng, loose);
                        loose.push(',');
                        tight.push(',');
                    }
                    value(rng, depth + 1, loose, tight);
                }
                space(rng, loose);
                String::from("]")
            }
            _ => {
                loose.push('{');
                tight.push('{');
                for n in 0..rng.next(4) {
                    if n > 0 {
                        space(rng, loose);
                        loose.push(',');
                        tight.push(',');
                    }
                    space(rng, loose);
                    let key = format!("\"k{n}\"");
                    loose.push_str(&key);
                    tight.push_str(&key);
                    space(rng, loose);
                    loose.push(':');
                    tight.push(':');
                    value(rng, depth + 1, loose, tight);
                }
                space(rng, loose);
                String::from("}")
            }
        };
        loose.push_str(&token);
        tight.push_str(&token);
        space(rng, loose);
    }

    #[test]
    fn random_documents_minify_to_their_tight_form() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut loose, mut tight) = (String::new(), String::new());
        for _ in 0..3_000 {
            value(&mut rng, 0, &mut loose, &mut tight);
            loose.push('\n');
            tight.push('\n');
        }
        let (out, stats) = run(&loose, true).unwrap();
        assert_eq!(out, tight);
        assert_eq!(stats.records, 3_000);
        // Already-minified input comes back unchanged.
        assert_eq!(run(&tight, true).unwrap().0, tight);
        // Every truncation is either an error or a valid prefix; none panics.
        for cut in (0..loose.len()).step_by(97) {
            if loose.is_char_boundary(cut) {
                let _ = run(&loose[..cut], true);
            }
        }
    }
}
