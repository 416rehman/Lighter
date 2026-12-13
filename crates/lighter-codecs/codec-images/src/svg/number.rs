//! Shortest-form number formatting for SVG attributes, path data and CSS.

/// How a number may be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Syntax {
    /// SVG number grammar (path data, points, lists): scientific notation allowed.
    Svg,
    /// Plain decimal only (CSS declarations, attributes parsed by CSS-ish grammars).
    Plain,
}

/// Decimal places kept when rounding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Precision {
    /// Keep the parsed value exactly (shortest round-trip form).
    Exact,
    /// Round to this many decimal places.
    Decimals(u8),
}

impl Precision {
    pub(crate) fn round(self, v: f64) -> f64 {
        match self {
            Precision::Exact => v,
            Precision::Decimals(d) => round(v, d),
        }
    }

    /// One unit in the last kept place (0 for exact).
    pub(crate) fn unit(self) -> f64 {
        match self {
            Precision::Exact => 0.0,
            Precision::Decimals(d) => 10f64.powi(-i32::from(d)),
        }
    }
}

/// Rounds half away from zero to `decimals` places. Values too large to carry fractional digits
/// are returned unchanged.
pub(crate) fn round(v: f64, decimals: u8) -> f64 {
    if !v.is_finite() {
        return v;
    }
    let m = 10f64.powi(i32::from(decimals.min(15)));
    let scaled = v * m;
    if !scaled.is_finite() || scaled.abs() >= 1e17 {
        return v;
    }
    let r = scaled.round() / m;
    if r == 0.0 { 0.0 } else { r }
}

/// Rounds to `digits` significant digits.
pub(crate) fn round_significant(v: f64, digits: u8) -> f64 {
    if v == 0.0 || !v.is_finite() {
        return v;
    }
    let magnitude = v.abs().log10().floor() as i32;
    let decimals = i32::from(digits) - 1 - magnitude;
    if decimals <= 0 {
        let m = 10f64.powi(-decimals);
        (v / m).round() * m
    } else {
        round(v, decimals.min(15) as u8)
    }
}

/// Formats `v` (already rounded as wanted) in its shortest valid form: no leading zero, no
/// trailing zeros, `-0` as `0`, and scientific notation when it is shorter and allowed.
pub(crate) fn format(v: f64, syntax: Syntax) -> String {
    let mut out = String::new();
    write(&mut out, v, syntax);
    out
}

/// Appends the shortest form of `v` to `out`. Non-finite values are written as `0` because SVG
/// has no syntax for them; callers never pass them (parsed input is checked first).
pub(crate) fn write(out: &mut String, v: f64, syntax: Syntax) {
    if !v.is_finite() || v == 0.0 {
        out.push('0');
        return;
    }
    let plain = format!("{v}");
    match plain.strip_prefix('-') {
        Some(digits) => emit(out, true, digits, syntax),
        None => emit(out, false, &plain, syntax),
    }
}

/// Appends `v` rounded to `p`, in the same form as `write(out, p.round(v), syntax)`.
///
/// Values on a decimal grid are formatted from their integer count of grid steps, which is
/// much cheaper than shortest round-trip formatting. With at most 15 significant digits the
/// grid spelling is the shortest one: every such decimal maps to a distinct `f64`.
pub(crate) fn write_at(out: &mut String, v: f64, p: Precision, syntax: Syntax) {
    let r = p.round(v);
    if let Precision::Decimals(d) = p
        && d <= 15
        && r.is_finite()
    {
        let steps = (r * 10f64.powi(i32::from(d))).round();
        if steps.abs() < 1e15 {
            write_steps(out, steps as i64, usize::from(d), syntax);
            return;
        }
    }
    write(out, r, syntax);
}

fn write_steps(out: &mut String, steps: i64, decimals: usize, syntax: Syntax) {
    if steps == 0 {
        out.push('0');
        return;
    }
    // Digits of |steps|, least significant first.
    let mut digits = [0u8; 20];
    let mut count = 0;
    let mut m = steps.unsigned_abs();
    while m > 0 {
        digits[count] = b'0' + (m % 10) as u8;
        m /= 10;
        count += 1;
    }
    let skip = digits[..decimals.min(count)].iter().take_while(|&&b| b == b'0').count();
    let mut plain = [0u8; 40];
    let mut len = 0;
    let mut push = |b: u8| {
        plain[len] = b;
        len += 1;
    };
    if count > decimals {
        for i in (decimals..count).rev() {
            push(digits[i]);
        }
    } else {
        push(b'0');
    }
    if skip < decimals {
        push(b'.');
        for i in (skip..decimals).rev() {
            push(if i < count { digits[i] } else { b'0' });
        }
    }
    match std::str::from_utf8(&plain[..len]) {
        Ok(text) => emit(out, steps < 0, text, syntax),
        Err(_) => write(out, steps as f64 / 10f64.powi(decimals as i32), syntax),
    }
}

/// Appends an unsigned plain decimal (`{}` formatting of a finite value) in its shortest form.
fn emit(out: &mut String, negative: bool, digits: &str, syntax: Syntax) {
    if negative {
        out.push('-');
    }
    let fixed = strip_leading_zero(digits);
    if syntax == Syntax::Svg
        && let Some(sci) = scientific(digits).filter(|sci| sci.len() < fixed.len())
    {
        out.push_str(&sci);
        return;
    }
    out.push_str(fixed);
}

fn strip_leading_zero(digits: &str) -> &str {
    match digits.strip_prefix("0.") {
        Some(_) => &digits[1..],
        None => digits,
    }
}

/// `100000` → `1e5`, `0.00012` → `12e-5`. Input is an unsigned plain decimal from `{}` formatting.
fn scientific(digits: &str) -> Option<String> {
    if let Some((int, frac)) = digits.split_once('.') {
        if int != "0" {
            return None;
        }
        let zeros = frac.bytes().take_while(|&b| b == b'0').count();
        if zeros < 2 {
            return None;
        }
        let mantissa = &frac[zeros..];
        let exp = frac.len();
        Some(format!("{mantissa}e-{exp}"))
    } else {
        let trailing = digits.bytes().rev().take_while(|&b| b == b'0').count();
        if trailing < 3 {
            return None;
        }
        Some(format!("{}e{}", &digits[..digits.len() - trailing], trailing))
    }
}

/// Decimal places written in a numeric token (`1.250` → 3, `12e-3` → 3, `1.5e2` → 0).
pub(crate) fn token_decimals(token: &str) -> u8 {
    let t = token.trim_start_matches(['+', '-']);
    let (mantissa, exp) = match t.find(['e', 'E']) {
        Some(i) => (&t[..i], t[i + 1..].parse::<i32>().unwrap_or(0)),
        None => (t, 0),
    };
    let frac = mantissa.split_once('.').map_or(0, |(_, f)| f.len() as i32);
    (frac - exp).clamp(0, 20) as u8
}

/// Largest number of decimal places among all numbers in `s` (path data, points, lists).
pub(crate) fn max_decimals(s: &str) -> u8 {
    let bytes = s.as_bytes();
    let mut max = 0u8;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() || b == b'.' {
            let start = i;
            let mut seen_dot = false;
            while i < bytes.len() {
                let c = bytes[i];
                if c.is_ascii_digit() {
                    i += 1;
                } else if c == b'.' && !seen_dot {
                    seen_dot = true;
                    i += 1;
                } else if (c == b'e' || c == b'E')
                    && i + 1 < bytes.len()
                    && (bytes[i + 1].is_ascii_digit()
                        || ((bytes[i + 1] == b'-' || bytes[i + 1] == b'+')
                            && i + 2 < bytes.len()
                            && bytes[i + 2].is_ascii_digit()))
                {
                    i += 2;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    break;
                } else {
                    break;
                }
            }
            max = max.max(token_decimals(&s[start..i]));
        } else {
            i += 1;
        }
    }
    max
}

/// Appends numbers separated minimally: no separator before `-`, or before `.` when the previous
/// number already has a decimal point (and no exponent).
/// What the last token written leaves for the separator before the next one.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Separators {
    /// The previous character written was part of a number.
    prev_number: bool,
    prev_has_dot: bool,
    prev_has_exp: bool,
}

impl Separators {
    fn needs_space(&self, token: &str) -> bool {
        self.prev_number
            && match token.as_bytes().first() {
                Some(b'-') => false,
                Some(b'.') => !self.prev_has_dot || self.prev_has_exp,
                _ => true,
            }
    }

    fn after_number(&mut self, token: &str) {
        self.prev_number = true;
        self.prev_has_exp = token.contains('e');
        self.prev_has_dot = token.contains('.');
    }

    /// Characters a number token adds, its separator included.
    pub(crate) fn token_len(&mut self, token: &str) -> usize {
        let len = token.len() + usize::from(self.needs_space(token));
        self.after_number(token);
        len
    }

    pub(crate) fn letter_len(&mut self) -> usize {
        self.prev_number = false;
        1
    }

    pub(crate) fn flag_len(&mut self) -> usize {
        let len = 1 + usize::from(self.prev_number);
        self.prev_number = false;
        len
    }
}

/// Writes number tokens with the fewest separators the SVG number grammar allows.
pub(crate) struct NumberWriter<'o> {
    pub out: &'o mut String,
    pub state: Separators,
}

impl<'o> NumberWriter<'o> {
    pub(crate) fn new(out: &'o mut String) -> Self {
        Self { out, state: Separators::default() }
    }

    /// Writes a command letter (or any non-number token); the next number needs no separator.
    pub(crate) fn letter(&mut self, c: char) {
        self.out.push(c);
        self.state.prev_number = false;
    }

    /// Writes a pre-formatted number token.
    pub(crate) fn token(&mut self, s: &str) {
        if self.state.needs_space(s) {
            self.out.push(' ');
        }
        self.out.push_str(s);
        self.state.after_number(s);
    }

    /// Writes an arc flag; flags never need a separator before the next value.
    pub(crate) fn flag(&mut self, f: bool) {
        if self.state.prev_number {
            // A flag directly after a number would be read as part of it.
            self.out.push(' ');
        }
        self.out.push(if f { '1' } else { '0' });
        self.state.prev_number = false;
    }

    pub(crate) fn number(&mut self, v: f64, precision: Precision) {
        let start = self.out.len();
        write_at(self.out, v, precision, Syntax::Svg);
        let token = &self.out[start..];
        let space = self.state.needs_space(token);
        let (has_exp, has_dot) = (token.contains('e'), token.contains('.'));
        if space {
            self.out.insert(start, ' ');
        }
        self.state.prev_number = true;
        self.state.prev_has_exp = has_exp;
        self.state.prev_has_dot = has_dot;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortest_forms() {
        assert_eq!(format(0.5, Syntax::Svg), ".5");
        assert_eq!(format(-0.5, Syntax::Svg), "-.5");
        assert_eq!(format(10.0, Syntax::Svg), "10");
        assert_eq!(format(-0.0, Syntax::Svg), "0");
        assert_eq!(format(100000.0, Syntax::Svg), "1e5");
        assert_eq!(format(100000.0, Syntax::Plain), "100000");
        assert_eq!(format(1000.0, Syntax::Svg), "1e3");
        assert_eq!(format(100.0, Syntax::Svg), "100");
        assert_eq!(format(0.00012, Syntax::Svg), "12e-5");
        assert_eq!(format(0.012, Syntax::Svg), ".012");
        assert_eq!(format(1e300, Syntax::Svg), "1e300");
        assert_eq!(format(f64::NAN, Syntax::Svg), "0");
    }

    #[test]
    fn grid_formatting_matches_shortest() {
        let values =
            [0.0, -0.0, 0.5, -0.5, 1.0, 10.0, 1000.0, 1500.0, 0.001, -0.00012, 123.456, 99.995, 1e14, 7e-9, 0.1 + 0.2];
        for v in values {
            for d in 0..=12u8 {
                for syntax in [Syntax::Svg, Syntax::Plain] {
                    let mut fast = String::new();
                    write_at(&mut fast, v, Precision::Decimals(d), syntax);
                    assert_eq!(fast, format(round(v, d), syntax), "{v} at {d}");
                }
            }
        }
        let mut s = String::new();
        let mut w = NumberWriter::new(&mut s);
        w.number(1.5, Precision::Decimals(2));
        w.number(0.25, Precision::Decimals(2));
        w.number(3.0, Precision::Decimals(2));
        w.number(-1.0, Precision::Decimals(2));
        assert_eq!(s, "1.5.25 3-1");
    }

    #[test]
    fn rounding() {
        assert_eq!(round(1.23456, 2), 1.23);
        assert_eq!(round(-1.235, 2), -1.24);
        assert_eq!(round(0.1 + 0.2, 3), 0.3);
        assert_eq!(round(-0.0001, 2), 0.0);
        assert_eq!(round(1e300, 2), 1e300);
        assert_eq!(round_significant(0.0123456789, 6), 0.0123457);
        assert_eq!(round_significant(123456789.0, 3), 123000000.0);
    }

    #[test]
    fn decimals_of_tokens() {
        assert_eq!(token_decimals("1.250"), 3);
        assert_eq!(token_decimals("12e-3"), 3);
        assert_eq!(token_decimals("1.5e2"), 0);
        assert_eq!(token_decimals("-.5"), 1);
        assert_eq!(max_decimals("M10.5 20.125L1e-4,3"), 4);
        assert_eq!(max_decimals("a5 5 0 01.5 2"), 1);
    }

    #[test]
    fn number_separators() {
        let mut s = String::new();
        let mut w = NumberWriter::new(&mut s);
        w.letter('M');
        w.number(0.5, Precision::Exact);
        w.number(0.5, Precision::Exact);
        w.number(-1.0, Precision::Exact);
        w.number(2.0, Precision::Exact);
        w.number(0.25, Precision::Exact);
        w.number(1e5, Precision::Exact);
        w.number(0.5, Precision::Exact);
        assert_eq!(s, "M.5.5-1 2 .25 1e5 .5");
    }
}
