//! Validation of what a plugin says about itself, and the `'static` form the registry needs.

use lighter_plugin_sdk::{ParamDef, ParamKind, common};

use super::bindings::{GuestParamDef, GuestParamKind, PluginInfo};

const MAX_ID: usize = 32;
const MAX_DISPLAY_NAME: usize = 24;
const MAX_EXTENSIONS: usize = 32;
const MAX_EXTENSION: usize = 16;
const MAX_PARAMS: usize = 32;
const MAX_KEY: usize = 32;
const MAX_LABEL: usize = 32;
const MAX_HELP: usize = 240;
const MAX_OPTIONS: usize = 32;
const MAX_OPTION: usize = 32;
const MAX_UNIT: usize = 8;

/// Scopes the cascade and the CLI already use (`--all.*`).
const RESERVED_IDS: &[&str] = &["all"];

/// A validated plugin description, leaked once per distinct plugin binary.
#[derive(Debug)]
pub(crate) struct PluginStatics {
    pub id: &'static str,
    pub group_id: &'static str,
    pub display_name: &'static str,
    pub extensions: &'static [&'static str],
    pub params: &'static [ParamDef],
}

/// Checks and normalizes `info`, then leaks it. Leaks are bounded: the loader memoizes the
/// result per plugin binary for the life of the process.
pub(crate) fn validate(info: PluginInfo) -> Result<&'static PluginStatics, String> {
    let id = identifier(&info.id, "plugin id")?;
    let group_id = identifier(&info.group_id, "group id")?;
    let display_name = match info.display_name.trim() {
        "" => id.to_ascii_uppercase(),
        name => text(name, MAX_DISPLAY_NAME, "display name")?,
    };

    if info.extensions.len() > MAX_EXTENSIONS {
        return Err(format!("declares {} extensions; at most {MAX_EXTENSIONS} are allowed", info.extensions.len()));
    }
    let mut extensions: Vec<String> = Vec::with_capacity(info.extensions.len());
    for raw in &info.extensions {
        let ext = raw.trim().trim_start_matches('.').to_ascii_lowercase();
        if ext.is_empty() || ext.len() > MAX_EXTENSION || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(format!(
                "extension {raw:?} is invalid: use 1–{MAX_EXTENSION} letters or digits without the dot"
            ));
        }
        if !extensions.contains(&ext) {
            extensions.push(ext);
        }
    }

    if info.params.len() > MAX_PARAMS {
        return Err(format!("declares {} parameters; at most {MAX_PARAMS} are allowed", info.params.len()));
    }
    let mut params = Vec::with_capacity(info.params.len());
    for raw in info.params {
        let param = param(raw)?;
        if params.iter().any(|p: &ParamDef| p.key == param.key) {
            return Err(format!("parameter `{}` is declared twice", param.key));
        }
        params.push(param);
    }

    Ok(Box::leak(Box::new(PluginStatics {
        id: leak(id),
        group_id: leak(group_id),
        display_name: leak(display_name),
        extensions: Box::leak(extensions.into_iter().map(leak).collect::<Vec<_>>().into_boxed_slice()),
        params: Box::leak(params.into_boxed_slice()),
    })))
}

fn param(raw: GuestParamDef) -> Result<ParamDef, String> {
    let key = raw.key.trim();
    let valid_key = key.len() <= MAX_KEY
        && key.starts_with(|c: char| c.is_ascii_lowercase())
        && key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !valid_key {
        return Err(format!(
            "parameter key {:?} is invalid: use 1–{MAX_KEY} of a-z, 0-9 and _, starting with a letter",
            raw.key
        ));
    }
    if common::COMMON.iter().any(|c| c.key == key) {
        return Err(format!("parameter `{key}` clashes with Lighter's common `{key}` setting"));
    }
    let label = match raw.label.trim() {
        "" => key.replace('_', " "),
        label => label.to_owned(),
    };
    let label = text(&label, MAX_LABEL, &format!("label of `{key}`"))?.to_uppercase();
    let help = text(raw.help.trim(), MAX_HELP, &format!("help of `{key}`"))?;
    let kind = kind(key, raw.kind)?;
    let def = ParamDef::new(leak(key.to_owned()), leak(label), kind);
    Ok(def.with_help(leak(help)))
}

fn kind(key: &str, raw: GuestParamKind) -> Result<ParamKind, String> {
    Ok(match raw {
        GuestParamKind::Enum(e) => {
            if e.options.is_empty() || e.options.len() > MAX_OPTIONS {
                return Err(format!("`{key}` needs 1–{MAX_OPTIONS} options, not {}", e.options.len()));
            }
            let mut options = Vec::with_capacity(e.options.len());
            let mut slugs: Vec<String> = Vec::with_capacity(e.options.len());
            for option in &e.options {
                let option = text(option.trim(), MAX_OPTION, &format!("an option of `{key}`"))?;
                let slug: String =
                    option.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
                if slug.is_empty() || slugs.contains(&slug) {
                    return Err(format!(
                        "option {option:?} of `{key}` must contain letters or digits and differ from the other options"
                    ));
                }
                slugs.push(slug);
                options.push(leak(option));
            }
            let default_idx = usize::try_from(e.default_index).unwrap_or(usize::MAX);
            if default_idx >= options.len() {
                return Err(format!("default index {} of `{key}` is out of range", e.default_index));
            }
            ParamKind::Enum { options: Box::leak(options.into_boxed_slice()), default_idx }
        }
        GuestParamKind::Number(n) => {
            let finite = [n.min, n.max, n.step, n.default].iter().all(|v| v.is_finite());
            if !finite || n.min > n.max || n.step < 0.0 || !(n.min..=n.max).contains(&n.default) {
                return Err(format!(
                    "`{key}` needs finite min ≤ default ≤ max and step ≥ 0 (got min {}, max {}, step {}, default {})",
                    n.min, n.max, n.step, n.default
                ));
            }
            let unit = text(n.unit.trim(), MAX_UNIT, &format!("unit of `{key}`"))?;
            ParamKind::Number { min: n.min, max: n.max, step: n.step, default: n.default, unit: leak(unit) }
        }
        GuestParamKind::ByteSize(b) => ParamKind::ByteSize { default: b.default.filter(|&v| v > 0) },
        GuestParamKind::Bool(b) => ParamKind::Bool { default: b.default },
    })
}

/// Lowercase `[a-z0-9-]`, starting with a letter, no trailing or doubled `-`.
fn identifier(raw: &str, what: &str) -> Result<String, String> {
    let valid = !raw.is_empty()
        && raw.len() <= MAX_ID
        && raw.starts_with(|c: char| c.is_ascii_lowercase())
        && !raw.ends_with('-')
        && !raw.contains("--")
        && raw.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !valid {
        return Err(format!(
            "{what} {raw:?} is invalid: use 1–{MAX_ID} of a-z, 0-9 and single hyphens, starting with a letter"
        ));
    }
    if RESERVED_IDS.contains(&raw) {
        return Err(format!("{what} `{raw}` is reserved"));
    }
    Ok(raw.to_owned())
}

/// Text shown to users: no control characters, at most `max` characters.
fn text(raw: &str, max: usize, what: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("{what} contains control characters"));
    }
    if raw.chars().count() > max {
        return Err(format!("{what} is longer than {max} characters"));
    }
    Ok(raw.to_owned())
}

/// Untrusted text from a running plugin made safe to show: control characters become spaces,
/// runs of whitespace collapse, and the result is cut to `max` bytes on a char boundary.
pub(crate) fn clean_text(raw: &str, max: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max));
    let mut pending_space = false;
    for c in raw.chars() {
        if c.is_whitespace() || c.is_control() {
            pending_space = !out.is_empty();
            continue;
        }
        let extra = c.len_utf8() + usize::from(pending_space);
        if out.len() + extra > max {
            let mut cut = max.saturating_sub('…'.len_utf8());
            while !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut.min(out.len()));
            if max >= '…'.len_utf8() {
                out.push('…');
            }
            return out;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(c);
    }
    out
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

#[cfg(test)]
mod tests {
    use super::super::bindings::exports::lighter::plugin::codec::{BoolParam, ByteSizeParam, EnumParam, NumberParam};
    use super::*;

    fn info() -> PluginInfo {
        PluginInfo {
            id: "jsonl".into(),
            group_id: "misc".into(),
            display_name: String::new(),
            extensions: vec![".JSONL".into(), "ndjson".into(), "jsonl".into()],
            params: vec![
                GuestParamDef {
                    key: "drop_empty_lines".into(),
                    label: "Drop empty lines".into(),
                    help: "Remove blank lines".into(),
                    kind: GuestParamKind::Bool(BoolParam { default: true }),
                },
                GuestParamDef {
                    key: "mode".into(),
                    label: String::new(),
                    help: String::new(),
                    kind: GuestParamKind::Enum(EnumParam {
                        options: vec!["Fast".into(), "H.265".into()],
                        default_index: 1,
                    }),
                },
                GuestParamDef {
                    key: "level".into(),
                    label: "Level".into(),
                    help: String::new(),
                    kind: GuestParamKind::Number(NumberParam {
                        min: 1.0,
                        max: 9.0,
                        step: 1.0,
                        default: 6.0,
                        unit: String::new(),
                    }),
                },
                GuestParamDef {
                    key: "limit".into(),
                    label: "Limit".into(),
                    help: String::new(),
                    kind: GuestParamKind::ByteSize(ByteSizeParam { default: Some(0) }),
                },
            ],
        }
    }

    #[test]
    fn normalizes_a_valid_description() {
        let s = validate(info()).unwrap();
        assert_eq!(s.id, "jsonl");
        assert_eq!(s.display_name, "JSONL");
        assert_eq!(s.extensions, ["jsonl", "ndjson"]);
        assert_eq!(s.params[0].label, "DROP EMPTY LINES");
        assert_eq!(s.params[0].help, "Remove blank lines");
        assert_eq!(s.params[1].label, "MODE");
        assert_eq!(s.params[1].kind, ParamKind::Enum { options: &["Fast", "H.265"], default_idx: 1 });
        assert_eq!(s.params[1].parse("h265").unwrap(), lighter_plugin_sdk::ParamValue::Enum(1));
        assert_eq!(s.params[3].kind, ParamKind::ByteSize { default: None });
    }

    #[test]
    fn rejects_bad_identifiers() {
        for id in ["", "JSONL", "1abc", "a_b", "a--b", "a-", "all", "ä", &"x".repeat(33)] {
            let mut i = info();
            i.id = id.into();
            assert!(validate(i).is_err(), "{id:?} accepted");
        }
        let mut i = info();
        i.group_id = "Misc".into();
        assert!(validate(i).unwrap_err().contains("group id"));
    }

    type Mutation = fn(&mut PluginInfo);

    #[test]
    fn rejects_bad_params() {
        let cases: Vec<(Mutation, &str)> = vec![
            (|i| i.params[0].key = "intensity".into(), "common"),
            (|i| i.params[0].key = "__quality".into(), "invalid"),
            (|i| i.params[1].key = "drop_empty_lines".into(), "twice"),
            (|i| i.params[0].label = "a\nb".into(), "control"),
            (|i| i.params[0].label = "x".repeat(40), "longer"),
            (|i| i.params[1].kind = GuestParamKind::Enum(EnumParam { options: vec![], default_index: 0 }), "options"),
            (
                |i| {
                    i.params[1].kind =
                        GuestParamKind::Enum(EnumParam { options: vec!["A".into(), "a".into()], default_index: 0 })
                },
                "differ",
            ),
            (
                |i| i.params[1].kind = GuestParamKind::Enum(EnumParam { options: vec!["A".into()], default_index: 1 }),
                "out of range",
            ),
            (
                |i| {
                    i.params[2].kind = GuestParamKind::Number(NumberParam {
                        min: 0.0,
                        max: 1.0,
                        step: 0.1,
                        default: f64::NAN,
                        unit: String::new(),
                    })
                },
                "finite",
            ),
            (
                |i| {
                    i.params[2].kind = GuestParamKind::Number(NumberParam {
                        min: 2.0,
                        max: 1.0,
                        step: 0.1,
                        default: 1.5,
                        unit: String::new(),
                    })
                },
                "finite",
            ),
            (|i| i.extensions.push("tar.gz".into()), "extension"),
            (|i| i.display_name = "\u{7}".into(), "control"),
        ];
        for (mutate, needle) in cases {
            let mut i = info();
            mutate(&mut i);
            let err = validate(i).unwrap_err();
            assert!(err.contains(needle), "{err:?} lacks {needle:?}");
        }
    }

    #[test]
    fn clean_text_is_bounded_and_printable() {
        assert_eq!(clean_text("  a\n\tb\u{1b}[31m  c ", 100), "a b [31m c");
        assert_eq!(clean_text("abcdef", 4), "a…");
        assert_eq!(clean_text("ééééé", 5), "é…");
        assert_eq!(clean_text("", 10), "");
        assert!(clean_text(&"é".repeat(1000), 1024).len() <= 1024);
    }
}
