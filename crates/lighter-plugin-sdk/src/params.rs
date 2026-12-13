use std::fmt;

use crate::bytesize;

/// The kind and default of a user-facing parameter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamKind {
    Enum { options: &'static [&'static str], default_idx: usize },
    Number { min: f64, max: f64, step: f64, default: f64, unit: &'static str },
    ByteSize { default: Option<u64> },
    Bool { default: bool },
}

/// A parameter declared by a group or codec. Generates UI controls, CLI flags and the
/// server's JSON schema.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamDef {
    /// Machine key, lowercase with `_` (`max_size`). CLI flags use `-` (`--max-size`).
    pub key: &'static str,
    /// Display label, uppercase in the compartment (`MAX SIZE`).
    pub label: &'static str,
    pub kind: ParamKind,
    /// One sentence for CLI help, the JSON schema description and accessibility.
    pub help: &'static str,
}

impl ParamDef {
    pub const fn new(key: &'static str, label: &'static str, kind: ParamKind) -> Self {
        Self { key, label, kind, help: "" }
    }

    pub const fn with_help(mut self, help: &'static str) -> Self {
        self.help = help;
        self
    }

    /// The default value declared by the definition.
    pub fn default_value(&self) -> ParamValue {
        match self.kind {
            ParamKind::Enum { default_idx, .. } => ParamValue::Enum(default_idx as u16),
            ParamKind::Number { default, .. } => ParamValue::Number(default),
            ParamKind::ByteSize { default } => ParamValue::ByteSize(default),
            ParamKind::Bool { default } => ParamValue::Bool(default),
        }
    }

    /// CLI/TOML spelling of the key (`max-size`).
    pub fn flag_key(&self) -> String {
        self.key.replace('_', "-")
    }

    /// Enum options as stable slugs (`Lossless` → `lossless`, `H.265` → `h265`).
    pub fn option_slugs(&self) -> Vec<String> {
        match self.kind {
            ParamKind::Enum { options, .. } => options.iter().map(|o| slug(o)).collect(),
            _ => Vec::new(),
        }
    }

    /// Display text of an enum option.
    pub fn option_label(&self, index: u16) -> Option<&'static str> {
        match self.kind {
            ParamKind::Enum { options, .. } => options.get(index as usize).copied(),
            _ => None,
        }
    }

    /// Clamp, snap and type-check a value against this definition.
    pub fn validate(&self, value: ParamValue) -> Result<ParamValue, ParseParamError> {
        match (self.kind, value) {
            (ParamKind::Enum { options, .. }, ParamValue::Enum(i)) if (i as usize) < options.len() => Ok(value),
            (ParamKind::Number { min, max, step, .. }, ParamValue::Number(n)) if n.is_finite() => {
                let clamped = n.clamp(min, max);
                let snapped = if step > 0.0 { min + ((clamped - min) / step).round() * step } else { clamped };
                Ok(ParamValue::Number(snapped.clamp(min, max)))
            }
            (ParamKind::ByteSize { .. }, ParamValue::Number(n))
                if self.key == "max_size" && (1.0..=100.0).contains(&n) && n.fract() == 0.0 =>
            {
                Ok(value)
            }
            (ParamKind::ByteSize { .. }, ParamValue::ByteSize(b)) => Ok(ParamValue::ByteSize(b.filter(|&v| v > 0))),
            (ParamKind::Bool { .. }, ParamValue::Bool(_)) => Ok(value),
            _ => Err(ParseParamError { key: self.key, input: value.to_string(), expected: self.expected() }),
        }
    }

    /// Parse user text (CLI flag, TOML string, web form field).
    pub fn parse(&self, input: &str) -> Result<ParamValue, ParseParamError> {
        let trimmed = input.trim();
        let err = || ParseParamError { key: self.key, input: input.to_owned(), expected: self.expected() };
        let value = match self.kind {
            ParamKind::Enum { options, .. } => {
                let wanted = slug(trimmed);
                let idx = options.iter().position(|o| slug(o) == wanted).ok_or_else(err)?;
                ParamValue::Enum(idx as u16)
            }
            ParamKind::Number { .. } => ParamValue::Number(trimmed.parse::<f64>().map_err(|_| err())?),
            ParamKind::ByteSize { .. } if self.key == "max_size" && trimmed.ends_with('%') => {
                let digits = &trimmed[..trimmed.len() - 1];
                if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(err());
                }
                ParamValue::Number(digits.parse::<u8>().map_err(|_| err())?.into())
            }
            ParamKind::ByteSize { .. } => ParamValue::ByteSize(bytesize::parse(trimmed).map_err(|_| err())?),
            ParamKind::Bool { .. } => ParamValue::Bool(match trimmed.to_ascii_lowercase().as_str() {
                "true" | "on" | "yes" | "1" => true,
                "false" | "off" | "no" | "0" => false,
                _ => return Err(err()),
            }),
        };
        self.validate(value)
    }

    /// Render a value the way the UI and CLI display it (`Balanced`, `150`, `2 MB`, `On`).
    pub fn display(&self, value: ParamValue) -> String {
        match (self.kind, value) {
            (ParamKind::Enum { options, .. }, ParamValue::Enum(i)) => {
                options.get(i as usize).copied().unwrap_or("?").to_owned()
            }
            (ParamKind::Number { unit, step, .. }, ParamValue::Number(n)) => {
                let digits = if step >= 1.0 || step <= 0.0 { 0 } else { (-step.log10()).ceil() as usize };
                if unit.is_empty() { format!("{n:.digits$}") } else { format!("{n:.digits$} {unit}") }
            }
            (ParamKind::ByteSize { .. }, ParamValue::Number(n)) if self.key == "max_size" => format!("{n}%"),
            (ParamKind::ByteSize { .. }, ParamValue::ByteSize(Some(b))) => bytesize::format_si_compact(b),
            (ParamKind::ByteSize { .. }, ParamValue::ByteSize(None)) => "Off".to_owned(),
            (ParamKind::Bool { .. }, ParamValue::Bool(b)) => if b { "On" } else { "Off" }.to_owned(),
            _ => value.to_string(),
        }
    }

    fn expected(&self) -> String {
        match self.kind {
            ParamKind::Enum { options, .. } => {
                let slugs: Vec<String> = options.iter().map(|o| slug(o)).collect();
                format!("one of: {}", slugs.join(", "))
            }
            ParamKind::Number { min, max, unit, .. } => {
                format!(
                    "a number from {min} to {max}{}",
                    if unit.is_empty() { String::new() } else { format!(" ({unit})") }
                )
            }
            ParamKind::ByteSize { .. } if self.key == "max_size" => {
                "a size such as 2MB, a percentage from 1% to 100%, or off".to_owned()
            }
            ParamKind::ByteSize { .. } => "a size such as 500KB, 2MB, 1.5GiB, or off".to_owned(),
            ParamKind::Bool { .. } => "on or off".to_owned(),
        }
    }
}

/// Lowercase ASCII alphanumerics; everything else is dropped. `H.265` → `h265`.
pub(crate) fn slug(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// A concrete parameter value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamValue {
    Enum(u16),
    Number(f64),
    ByteSize(Option<u64>),
    Bool(bool),
}

impl fmt::Display for ParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParamValue::Enum(i) => write!(f, "option #{i}"),
            ParamValue::Number(n) => write!(f, "{n}"),
            ParamValue::ByteSize(Some(b)) => write!(f, "{}", bytesize::format_si(*b)),
            ParamValue::ByteSize(None) => f.write_str("off"),
            ParamValue::Bool(b) => write!(f, "{b}"),
        }
    }
}

/// A value that does not fit its definition.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseParamError {
    pub key: &'static str,
    pub input: String,
    pub expected: String,
}

impl fmt::Display for ParseParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid value {:?} for {}: expected {}", self.input, self.key.replace('_', "-"), self.expected)
    }
}

impl std::error::Error for ParseParamError {}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVEL: ParamDef = ParamDef::new(
        "intensity",
        "INTENSITY",
        ParamKind::Enum { options: &["Lossless", "Balanced", "Aggressive"], default_idx: 1 },
    );
    const DPI: ParamDef =
        ParamDef::new("dpi", "DPI", ParamKind::Number { min: 36.0, max: 600.0, step: 1.0, default: 150.0, unit: "" });
    const CODEC: ParamDef =
        ParamDef::new("codec", "CODEC", ParamKind::Enum { options: &["H.265", "AV1", "H.264"], default_idx: 0 });

    #[test]
    fn enum_parse_is_case_and_punctuation_insensitive() {
        assert_eq!(LEVEL.parse("aggressive").unwrap(), ParamValue::Enum(2));
        assert_eq!(LEVEL.parse(" Lossless ").unwrap(), ParamValue::Enum(0));
        assert_eq!(CODEC.parse("h265").unwrap(), ParamValue::Enum(0));
        assert_eq!(CODEC.parse("H.264").unwrap(), ParamValue::Enum(2));
        assert!(LEVEL.parse("extreme").is_err());
    }

    #[test]
    fn numbers_clamp_and_snap() {
        assert_eq!(DPI.parse("72.4").unwrap(), ParamValue::Number(72.0));
        assert_eq!(DPI.parse("9000").unwrap(), ParamValue::Number(600.0));
        assert!(DPI.parse("NaN").is_err());
        assert_eq!(DPI.display(ParamValue::Number(150.0)), "150");
    }

    #[test]
    fn defaults_and_display() {
        assert_eq!(LEVEL.default_value(), ParamValue::Enum(1));
        assert_eq!(LEVEL.display(ParamValue::Enum(1)), "Balanced");
        assert_eq!(LEVEL.option_slugs(), vec!["lossless", "balanced", "aggressive"]);
        let size = ParamDef::new("max_size", "MAX SIZE", ParamKind::ByteSize { default: None });
        assert_eq!(size.parse("2MB").unwrap(), ParamValue::ByteSize(Some(2_000_000)));
        assert_eq!(size.parse("off").unwrap(), ParamValue::ByteSize(None));
        assert_eq!(size.display(ParamValue::ByteSize(Some(1_000_000))), "1 MB");
        assert_eq!(size.flag_key(), "max-size");
    }
}
