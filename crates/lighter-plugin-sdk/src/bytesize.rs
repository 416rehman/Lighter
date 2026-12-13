//! Byte-size parsing and SI formatting shared by every surface.

use std::fmt;

const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

/// A size string that could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseSizeError(pub String);

impl fmt::Display for ParseSizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid size {:?}: use a number with an optional unit (500KB, 2MB, 1.5GiB) or off", self.0)
    }
}

impl std::error::Error for ParseSizeError {}

/// Parse `500k`, `2MB`, `1.5 MiB`, `1000`, `off`, `none`. Decimal units (KB = 1000) unless the
/// unit carries an `i` (KiB = 1024). `off`/`none`/empty yields `None`.
pub fn parse(input: &str) -> Result<Option<u64>, ParseSizeError> {
    let s = input.trim();
    let lower = s.to_ascii_lowercase();
    if lower.is_empty() || lower == "off" || lower == "none" || lower == "—" || lower == "-" {
        return Ok(None);
    }
    let split = lower.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '_')).unwrap_or(lower.len());
    let (num, unit) = lower.split_at(split);
    let num: String = num.chars().filter(|&c| c != '_').collect();
    let value: f64 = num.parse().map_err(|_| ParseSizeError(input.to_owned()))?;
    let multiplier: f64 = match unit.trim() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "m" | "mb" => 1e6,
        "g" | "gb" => 1e9,
        "t" | "tb" => 1e12,
        "ki" | "kib" => 1024.0,
        "mi" | "mib" => 1024.0 * 1024.0,
        "gi" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "ti" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return Err(ParseSizeError(input.to_owned())),
    };
    let bytes = value * multiplier;
    if !bytes.is_finite() || bytes < 0.0 || bytes > u64::MAX as f64 {
        return Err(ParseSizeError(input.to_owned()));
    }
    let bytes = bytes.round() as u64;
    Ok(if bytes == 0 { None } else { Some(bytes) })
}

fn scaled(bytes: u64) -> (f64, &'static str) {
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    // 999.96 KB rounds to "1000.0 KB"; promote instead.
    if unit < UNITS.len() - 1 && (value * 10.0).round() >= 10_000.0 {
        value /= 1000.0;
        unit += 1;
    }
    (value, UNITS[unit])
}

/// Measured sizes: one decimal (`18.4 MB`, `42.0 MB`, `412.6 GB`); bytes stay integral (`512 B`).
pub fn format_si(bytes: u64) -> String {
    let (value, unit) = scaled(bytes);
    if unit == "B" { format!("{bytes} B") } else { format!("{value:.1} {unit}") }
}

/// Parameter values the user typed: a trailing `.0` is dropped (`2 MB`, `1.5 MB`).
pub fn format_si_compact(bytes: u64) -> String {
    let (value, unit) = scaled(bytes);
    if unit == "B" {
        return format!("{bytes} B");
    }
    let s = format!("{value:.1}");
    let s = s.strip_suffix(".0").unwrap_or(&s);
    format!("{s} {unit}")
}

/// `before → after`, both with units (`18.4 MB → 2.1 MB`, reference renders 03, 07, 13).
pub fn format_transition(before: u64, after: u64) -> String {
    format!("{} \u{2192} {}", format_si(before), format_si(after))
}

/// Savings as a whole percent (`88` for 18.4 MB → 2.1 MB). Never negative.
pub fn savings_percent(before: u64, after: u64) -> u8 {
    if before == 0 || after >= before {
        return 0;
    }
    let saved = (before - after) as f64 / before as f64 * 100.0;
    saved.round().clamp(0.0, 100.0) as u8
}

/// `−88%` with U+2212, or `0%` when nothing was saved.
pub fn format_savings(before: u64, after: u64) -> String {
    match savings_percent(before, after) {
        0 => "0%".to_owned(),
        p => format!("\u{2212}{p}%"),
    }
}

/// Counts for chips and aggregates: `920`, `4.2k`, `1.8k`, `12k`, `1.2M`.
pub fn format_count_short(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=9_999 => trim_point(format!("{:.1}k", n as f64 / 1e3)),
        10_000..=999_999 => format!("{}k", n / 1000),
        _ => trim_point(format!("{:.1}M", n as f64 / 1e6)),
    }
}

/// Grouped thousands for aggregates: `1,000,000`.
pub fn format_count_grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn trim_point(s: String) -> String {
    s.replace(".0k", "k").replace(".0M", "M")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units() {
        assert_eq!(parse("2MB").unwrap(), Some(2_000_000));
        assert_eq!(parse("1.5 mb").unwrap(), Some(1_500_000));
        assert_eq!(parse("500k").unwrap(), Some(500_000));
        assert_eq!(parse("1MiB").unwrap(), Some(1_048_576));
        assert_eq!(parse("1000").unwrap(), Some(1000));
        assert_eq!(parse("off").unwrap(), None);
        assert_eq!(parse("").unwrap(), None);
        assert!(parse("12 parsecs").is_err());
        assert!(parse("-5MB").is_err());
    }

    #[test]
    fn formats_like_the_reference_renders() {
        assert_eq!(format_si(18_400_000), "18.4 MB");
        assert_eq!(format_si(2_100_000), "2.1 MB");
        assert_eq!(format_si(412_600_000_000), "412.6 GB");
        assert_eq!(format_si(42_000_000), "42.0 MB");
        assert_eq!(format_si(512), "512 B");
        assert_eq!(format_si(999_960), "1.0 MB");
        assert_eq!(format_si_compact(2_000_000), "2 MB");
        assert_eq!(format_si_compact(1_500_000), "1.5 MB");
        assert_eq!(format_transition(18_400_000, 2_100_000), "18.4 MB → 2.1 MB");
        assert_eq!(format_transition(2_100_000, 900_000), "2.1 MB → 900.0 KB");
        assert_eq!(format_savings(18_400_000, 2_100_000), "\u{2212}89%");
        assert_eq!(format_savings(100, 100), "0%");
        assert_eq!(savings_percent(100, 150), 0);
        assert_eq!(format_count_short(4210), "4.2k");
        assert_eq!(format_count_short(1840), "1.8k");
        assert_eq!(format_count_short(920), "920");
        assert_eq!(format_count_grouped(1_000_000), "1,000,000");
        assert_eq!(format_count_grouped(4210), "4,210");
    }
}
