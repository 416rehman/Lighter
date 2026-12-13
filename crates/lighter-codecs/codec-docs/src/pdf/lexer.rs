//! Content-stream tokenizer: yields each operator with its operands. It is tolerant the way
//! viewers are (stray delimiters, sloppy numbers) but reports what it cannot follow, such as an
//! inline image without an end marker, so callers never act on a misread stream.

const MAX_DEPTH: usize = 32;
const MAX_OPERANDS: usize = 1 << 16;
const MAX_ARRAY: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Operand {
    Num(f64),
    Name(Vec<u8>),
    Str(Vec<u8>),
    Array(Vec<Operand>),
    Bool(bool),
    /// Null and dictionaries: present but never inspected.
    Other,
}

impl Operand {
    pub(crate) fn num(&self) -> Option<f64> {
        match self {
            Operand::Num(n) => Some(*n),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LexError;

pub(crate) struct Lexer<'a> {
    data: &'a [u8],
    pos: usize,
}

fn is_white(c: u8) -> bool {
    matches!(c, b'\0' | b'\t' | b'\n' | b'\x0C' | b'\r' | b' ')
}

fn is_delim(c: u8) -> bool {
    matches!(c, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

fn is_regular(c: u8) -> bool {
    !is_white(c) && !is_delim(c)
}

enum Token<'a> {
    Operand(Operand),
    Keyword(&'a [u8]),
    ArrayEnd,
    DictEnd,
    Eof,
}

impl<'a> Lexer<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// The next operator, with its operands left in `operands`; `None` at the end.
    pub(crate) fn next_op(&mut self, operands: &mut Vec<Operand>) -> Result<Option<&'a [u8]>, LexError> {
        operands.clear();
        loop {
            match self.token(0)? {
                Token::Eof => return Ok(None),
                Token::Operand(o) => {
                    if operands.len() >= MAX_OPERANDS {
                        return Err(LexError);
                    }
                    operands.push(o);
                }
                // Unbalanced closers are ignored, as viewers do.
                Token::ArrayEnd | Token::DictEnd => {}
                Token::Keyword(b"BI") => {
                    self.skip_inline_image()?;
                    operands.clear();
                    return Ok(Some(b"EI"));
                }
                Token::Keyword(k) => return Ok(Some(k)),
            }
        }
    }

    fn skip_white(&mut self) {
        while let Some(&c) = self.data.get(self.pos) {
            if is_white(c) {
                self.pos += 1;
            } else if c == b'%' {
                while let Some(&c) = self.data.get(self.pos) {
                    if c == b'\r' || c == b'\n' {
                        break;
                    }
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn token(&mut self, depth: usize) -> Result<Token<'a>, LexError> {
        if depth > MAX_DEPTH {
            return Err(LexError);
        }
        loop {
            self.skip_white();
            let Some(&c) = self.data.get(self.pos) else { return Ok(Token::Eof) };
            return Ok(match c {
                b'(' => {
                    self.pos += 1;
                    Token::Operand(Operand::Str(self.literal_string()))
                }
                b'<' if self.data.get(self.pos + 1) == Some(&b'<') => {
                    self.pos += 2;
                    loop {
                        match self.token(depth + 1)? {
                            Token::DictEnd | Token::Eof => break,
                            _ => {}
                        }
                    }
                    Token::Operand(Operand::Other)
                }
                b'<' => {
                    self.pos += 1;
                    Token::Operand(Operand::Str(self.hex_string()))
                }
                b'>' if self.data.get(self.pos + 1) == Some(&b'>') => {
                    self.pos += 2;
                    Token::DictEnd
                }
                b'[' => {
                    self.pos += 1;
                    let mut items = Vec::new();
                    loop {
                        match self.token(depth + 1)? {
                            Token::ArrayEnd | Token::Eof => break,
                            Token::Operand(o) => {
                                if items.len() >= MAX_ARRAY {
                                    return Err(LexError);
                                }
                                items.push(o);
                            }
                            // Keywords inside arrays are malformed; keep going like viewers do.
                            Token::Keyword(_) | Token::DictEnd => {}
                        }
                    }
                    Token::Operand(Operand::Array(items))
                }
                b']' => {
                    self.pos += 1;
                    Token::ArrayEnd
                }
                b'/' => {
                    self.pos += 1;
                    Token::Operand(Operand::Name(self.name()))
                }
                b')' | b'>' | b'{' | b'}' => {
                    self.pos += 1;
                    continue;
                }
                _ => {
                    let start = self.pos;
                    while self.data.get(self.pos).is_some_and(|&c| is_regular(c)) {
                        self.pos += 1;
                    }
                    let word = &self.data[start..self.pos];
                    match word {
                        b"true" => Token::Operand(Operand::Bool(true)),
                        b"false" => Token::Operand(Operand::Bool(false)),
                        b"null" => Token::Operand(Operand::Other),
                        _ if matches!(word[0], b'+' | b'-' | b'.' | b'0'..=b'9') => {
                            Token::Operand(Operand::Num(parse_number(word)))
                        }
                        _ => Token::Keyword(word),
                    }
                }
            });
        }
    }

    fn name(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(&c) = self.data.get(self.pos) {
            if !is_regular(c) {
                break;
            }
            if c == b'#'
                && let Some(v) = self
                    .data
                    .get(self.pos + 1..self.pos + 3)
                    .and_then(|h| std::str::from_utf8(h).ok().and_then(|s| u8::from_str_radix(s, 16).ok()))
            {
                out.push(v);
                self.pos += 3;
                continue;
            }
            out.push(c);
            self.pos += 1;
        }
        out
    }

    fn literal_string(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut depth = 1usize;
        while let Some(&c) = self.data.get(self.pos) {
            self.pos += 1;
            match c {
                b'(' => {
                    depth += 1;
                    out.push(c);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    out.push(c);
                }
                b'\\' => {
                    let Some(&e) = self.data.get(self.pos) else { break };
                    self.pos += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0C),
                        b'0'..=b'7' => {
                            let mut v = u32::from(e - b'0');
                            for _ in 0..2 {
                                match self.data.get(self.pos) {
                                    Some(&d @ b'0'..=b'7') => {
                                        v = v * 8 + u32::from(d - b'0');
                                        self.pos += 1;
                                    }
                                    _ => break,
                                }
                            }
                            out.push(v as u8);
                        }
                        b'\r' => {
                            if self.data.get(self.pos) == Some(&b'\n') {
                                self.pos += 1;
                            }
                        }
                        b'\n' => {}
                        other => out.push(other),
                    }
                }
                _ => out.push(c),
            }
        }
        out
    }

    fn hex_string(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut high: Option<u8> = None;
        while let Some(&c) = self.data.get(self.pos) {
            self.pos += 1;
            if c == b'>' {
                break;
            }
            if let Some(v) = (c as char).to_digit(16) {
                match high.take() {
                    Some(h) => out.push(h << 4 | v as u8),
                    None => high = Some(v as u8),
                }
            }
        }
        if let Some(h) = high {
            out.push(h << 4);
        }
        out
    }

    /// Skips `BI <dict> ID <data> EI`. The data length comes from `/L` (PDF 2.0) or, for
    /// unfiltered images, from the dimensions; otherwise `EI` must be followed by plausible
    /// content (the check viewers use), or the stream is reported as unreadable.
    fn skip_inline_image(&mut self) -> Result<(), LexError> {
        let mut params: Vec<(Vec<u8>, Operand)> = Vec::new();
        let mut key: Option<Vec<u8>> = None;
        loop {
            match self.token(1)? {
                Token::Keyword(b"ID") => break,
                Token::Eof => return Err(LexError),
                Token::Operand(Operand::Name(n)) if key.is_none() => key = Some(n),
                Token::Operand(o) => {
                    if let Some(k) = key.take() {
                        if params.len() >= 64 {
                            return Err(LexError);
                        }
                        params.push((k, o));
                    }
                }
                Token::Keyword(_) => return Err(LexError),
                Token::ArrayEnd | Token::DictEnd => {}
            }
        }
        // One whitespace byte separates ID from the data.
        if self.data.get(self.pos).is_some_and(|&c| is_white(c)) {
            self.pos += 1;
        }
        let get = |names: &[&[u8]]| params.iter().find(|(k, _)| names.contains(&k.as_slice())).map(|(_, v)| v);
        let explicit = get(&[b"L", b"Length"]).and_then(Operand::num).filter(|n| *n >= 0.0).map(|n| n as usize);
        let filtered = get(&[b"F", b"Filter"]).is_some_and(|f| !matches!(f, Operand::Array(a) if a.is_empty()));
        let length = explicit.or_else(|| (!filtered).then(|| unfiltered_length(&params)).flatten());
        if let Some(len) = length {
            let end = self.pos.checked_add(len).filter(|&e| e <= self.data.len()).ok_or(LexError)?;
            self.pos = end;
            self.skip_white();
            if self.data[self.pos..].starts_with(b"EI") {
                self.pos += 2;
                return Ok(());
            }
            return Err(LexError);
        }
        let mut search = self.pos;
        while let Some(i) = crate::sniff::memfind(&self.data[search..], b"EI") {
            let at = search + i;
            let before_ok = at == 0 || is_white(self.data[at - 1]);
            let after = &self.data[at + 2..];
            let after_ok = after.first().is_none_or(|&c| is_white(c) || is_delim(c));
            if before_ok && after_ok && plausible_content(after) {
                self.pos = at + 2;
                return Ok(());
            }
            search = at + 2;
        }
        Err(LexError)
    }
}

fn unfiltered_length(params: &[(Vec<u8>, Operand)]) -> Option<usize> {
    let get = |names: &[&[u8]]| params.iter().find(|(k, _)| names.contains(&k.as_slice())).map(|(_, v)| v);
    let w = get(&[b"W", b"Width"])?.num()? as usize;
    let h = get(&[b"H", b"Height"])?.num()? as usize;
    let mask = matches!(get(&[b"IM", b"ImageMask"]), Some(Operand::Bool(true)));
    let bpc = if mask { 1 } else { get(&[b"BPC", b"BitsPerComponent"]).and_then(Operand::num).unwrap_or(8.0) as usize };
    let comps = match get(&[b"CS", b"ColorSpace"]) {
        _ if mask => 1,
        Some(Operand::Name(n)) => match n.as_slice() {
            b"G" | b"DeviceGray" | b"CalGray" | b"I" | b"Indexed" => 1,
            b"RGB" | b"DeviceRGB" | b"CalRGB" => 3,
            b"CMYK" | b"DeviceCMYK" => 4,
            _ => return None,
        },
        Some(Operand::Array(a)) if matches!(a.first(), Some(Operand::Name(n)) if n == b"I" || n == b"Indexed") => 1,
        _ => return None,
    };
    (w * comps * bpc).div_ceil(8).checked_mul(h)
}

/// After a real `EI` comes ordinary content: printable ASCII and whitespace.
fn plausible_content(after: &[u8]) -> bool {
    after.iter().take(32).all(|&c| c.is_ascii_graphic() || is_white(c))
}

fn parse_number(word: &[u8]) -> f64 {
    // Viewers accept forms such as `--1` or `1.2.3`; take the longest valid prefix.
    let s = std::str::from_utf8(word).unwrap_or("0");
    let s = s.trim_start_matches(['+']);
    let negative = s.starts_with('-');
    let digits = s.trim_start_matches('-');
    let mut end = 0;
    let mut dot = false;
    for (i, c) in digits.char_indices() {
        match c {
            '0'..='9' => end = i + 1,
            '.' if !dot => {
                dot = true;
                end = i + 1;
            }
            _ => break,
        }
    }
    let v: f64 = digits[..end].trim_end_matches('.').parse().or_else(|_| digits[..end].parse()).unwrap_or(0.0);
    let v = if negative { -v } else { v };
    if v.is_finite() { v } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(data: &[u8]) -> Result<Vec<(String, Vec<Operand>)>, LexError> {
        let mut lexer = Lexer::new(data);
        let mut operands = Vec::new();
        let mut out = Vec::new();
        while let Some(op) = lexer.next_op(&mut operands)? {
            out.push((String::from_utf8_lossy(op).into_owned(), operands.clone()));
        }
        Ok(out)
    }

    #[test]
    fn operators_and_operands() {
        let r = ops(
            b"q 1 0 0 1 -.5 +2 cm /Im#201 Do Q BT /F1 12 Tf (a\\(b\\)\\101\\\nc) Tj [<0041> -20 (x)] TJ ET % comment\n",
        )
        .unwrap();
        let names: Vec<&str> = r.iter().map(|(o, _)| o.as_str()).collect();
        assert_eq!(names, ["q", "cm", "Do", "Q", "BT", "Tf", "Tj", "TJ", "ET"]);
        assert_eq!(r[1].1[4], Operand::Num(-0.5));
        assert_eq!(r[2].1[0], Operand::Name(b"Im 1".to_vec()));
        assert_eq!(r[6].1[0], Operand::Str(b"a(b)Ac".to_vec()));
        assert_eq!(
            r[7].1[0],
            Operand::Array(vec![Operand::Str(vec![0, 0x41]), Operand::Num(-20.0), Operand::Str(b"x".to_vec())])
        );
        assert_eq!(parse_number(b"--3"), -3.0);
        assert_eq!(parse_number(b"1.2.3"), 1.2);
    }

    #[test]
    fn inline_images() {
        let r = ops(b"BI /W 2 /H 2 /CS /G /BPC 8 ID \x00EI\xff EI Q").unwrap();
        assert_eq!(r.iter().map(|(o, _)| o.as_str()).collect::<Vec<_>>(), ["EI", "Q"]);
        let r = ops(b"BI /W 4 /H 4 /F /AHx ID 00ff EI\nq Q").unwrap();
        assert_eq!(r.len(), 3);
        assert!(ops(b"BI /W 4 /H 4 /F /Fl ID \x00\x01\x02 never ends").is_err());
        assert!(ops(b"BI /W 400 /H 4 /CS /G ID short EI").is_err());
    }

    #[test]
    fn hostile_input_terminates() {
        let deep = vec![b'['; 10_000];
        assert!(ops(&deep).is_err());
        let _ = ops(b"<<<<>>>>)))]]]}}{{ (unterminated");
        let _ = ops(b"<abc");
    }
}
