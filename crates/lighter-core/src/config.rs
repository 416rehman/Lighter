//! Global Defaults (cascade tier 1), persisted as `config.toml`.
//!
//! ```toml
//! [all]
//! intensity = "balanced"
//! max_size = "2MB"
//!
//! [images]
//! format = "webp"
//!
//! [codec.png]
//! level = 4
//!
//! [shell]
//! mode = "app"          # app | background
//! submenu = false
//!
//! [performance]
//! eco_on_battery = true
//! hw_video_sessions = 2 # 1-4
//! workers = 0           # 0 = one per core, minus one for the UI
//!
//! [output]
//! auto_start = true
//! suffix = ".lighter"
//! folder = ""
//! ```
//!
//! Every value is validated against the registry schema. Invalid values are reported as
//! [`ConfigIssue`]s and ignored, but stay in the file untouched; unknown tables and keys (a
//! plugin that is not installed right now, a newer version's setting) are preserved, as are
//! comments and ordering. Saving is atomic, and a file that does not parse is backed up before
//! it is replaced.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use lighter_plugin_sdk::common::shell;
use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue};
use lighter_registry::SchemaDoc;
use toml_edit::{DocumentMut, Item, TableLike, Value};

/// `[shell]` keys, declared once in the SDK (`common::shell`) for every reader of them.
const SHELL_MODE: &str = shell::MODE.key;
const SHELL_SUBMENU: &str = shell::SUBMENU.key;
const SHELL_VIDEO_ACTION: &str = shell::VIDEO_ACTION.key;
const SHELL_IMAGE_ACTION: &str = shell::IMAGE_ACTION.key;
const SHELL_DOC_ACTION: &str = shell::DOC_ACTION.key;
const SHELL_AUDIO_ACTION: &str = shell::AUDIO_ACTION.key;

pub use lighter_plugin_sdk::common::shell::ShellAction;

/// Where a Global Default lives: `[all]`, `[<group>]` or `[codec.<id>]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConfigScope {
    All,
    Group(String),
    Codec(String),
}

impl ConfigScope {
    /// Parses `all`, `images`, `codec.png` (also `png` when `schema` knows that codec).
    pub fn parse(s: &str, schema: &SchemaDoc) -> Option<ConfigScope> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("all") {
            return Some(ConfigScope::All);
        }
        if let Some(id) = s.strip_prefix("codec.") {
            return schema.codecs.iter().find(|c| c.id == id).map(|c| ConfigScope::Codec(c.id.to_owned()));
        }
        if let Some(g) = schema.groups.iter().find(|g| g.id == s) {
            return Some(ConfigScope::Group(g.id.to_owned()));
        }
        schema.codecs.iter().find(|c| c.id == s).map(|c| ConfigScope::Codec(c.id.to_owned()))
    }
}

impl fmt::Display for ConfigScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigScope::All => f.write_str("all"),
            ConfigScope::Group(g) => f.write_str(g),
            ConfigScope::Codec(c) => write!(f, "codec.{c}"),
        }
    }
}

/// The parameter definition a key resolves to in a scope: common params everywhere, a group's
/// own params plus those of its codecs in a group scope, a codec's own params plus its group's
/// in a codec scope. `-` and `_` are interchangeable in keys.
pub fn find_def(schema: &SchemaDoc, scope: &ConfigScope, key: &str) -> Option<ParamDef> {
    let key = key.replace('-', "_");
    let find = |params: &[ParamDef]| params.iter().find(|p| p.key == key).copied();
    if let Some(d) = find(&schema.common) {
        return Some(d);
    }
    match scope {
        ConfigScope::All => None,
        ConfigScope::Group(g) => schema
            .groups
            .iter()
            .find(|s| s.id == g)
            .and_then(|s| find(&s.params))
            .or_else(|| schema.codecs.iter().filter(|c| c.group == g).find_map(|c| find(&c.params))),
        ConfigScope::Codec(c) => {
            let codec = schema.codecs.iter().find(|s| s.id == c)?;
            find(&codec.params)
                .or_else(|| schema.groups.iter().find(|g| g.id == codec.group).and_then(|g| find(&g.params)))
        }
    }
}

/// What the Windows Explorer / file-manager entry does on one click.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ShellMode {
    /// Open Lighter with the files loaded.
    #[default]
    App,
    /// Compress in the background with Global Defaults and show one notification.
    Background,
}

impl ShellMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ShellMode::App => "app",
            ShellMode::Background => "background",
        }
    }

    pub fn parse(s: &str) -> Option<ShellMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "app" | "slab" => Some(ShellMode::App),
            "background" | "instant" => Some(ShellMode::Background),
            _ => None,
        }
    }
}

/// `[shell]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShellSettings {
    pub mode: ShellMode,
    /// Show the `Make Lighter` submenu (Aggressive, Open in Lighter…) instead of one entry.
    pub submenu: bool,
    pub video_action: ShellAction,
    pub image_action: ShellAction,
    pub doc_action: ShellAction,
    pub audio_action: ShellAction,
}

/// `[performance]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerformanceSettings {
    /// Halve the compute pool while on battery.
    pub eco_on_battery: bool,
    /// Concurrent hardware video encoder sessions, 1-4.
    pub hw_video_sessions: u8,
    /// Compute workers; `None` = one per core minus one.
    pub workers: Option<usize>,
}

impl Default for PerformanceSettings {
    fn default() -> Self {
        PerformanceSettings { eco_on_battery: true, hw_video_sessions: 2, workers: None }
    }
}

/// `[output]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSettings {
    pub auto_start: bool,
    pub suffix: String,
    pub folder: String,
    pub preserve_timestamps: bool,
}

impl Default for OutputSettings {
    fn default() -> Self {
        OutputSettings {
            auto_start: true,
            suffix: crate::output::DEFAULT_SUFFIX.into(),
            folder: String::new(),
            preserve_timestamps: false,
        }
    }
}

/// Validates a custom output filename suffix or template. Empty is permitted for separate output folders.
pub fn validate_suffix(raw: &str) -> Result<String, String> {
    if raw.len() > 64 {
        return Err("File name pattern must be 64 characters or fewer".into());
    }
    if raw.chars().any(char::is_control)
        || raw.contains(['/', '\\', '<', '>', ':', '"', '|', '?', '*'])
        || raw.contains("..")
    {
        return Err("File name pattern cannot contain path separators or < > : \" | ? * ..".into());
    }
    Ok(raw.to_owned())
}

/// Normalizes a user-supplied output name template (`"{name}.lighter"` -> `".lighter"`, `"{name}"` -> `""`,
/// while keeping prefix or complex patterns such as `"small_{name}"` verbatim).
pub fn normalize_name_pattern(raw: &str) -> Result<String, String> {
    let valid = validate_suffix(raw)?;
    if let Some(rest) = valid.strip_prefix("{name}")
        && !rest.contains("{name}")
    {
        return Ok(rest.to_owned());
    }
    Ok(valid)
}

/// Formats a stored suffix/pattern for display in settings (`".lighter"` -> `"{name}.lighter"`).
pub fn display_name_pattern(stored: &str) -> String {
    if stored.contains("{name}") { stored.to_owned() } else { format!("{{name}}{stored}") }
}

/// Severity of a problem in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    /// The value was ignored.
    Error,
    /// Kept but not used (unknown key or scope).
    Warning,
}

/// One problem found while loading `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    pub severity: Severity,
    /// `[images] format`, `[codec.heic]`, or the file itself.
    pub location: String,
    pub message: String,
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let level = match self.severity {
            Severity::Error => "ignored",
            Severity::Warning => "note",
        };
        write!(f, "config.toml {}: {} ({level})", self.location, self.message)
    }
}

/// Saving or editing failed.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("unknown setting {key:?} for [{scope}]")]
    UnknownKey { scope: String, key: String },
    #[error("{0}")]
    InvalidValue(String),
    #[error("could not write {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Tier 1 of the cascade plus the shell and performance settings.
#[derive(Debug, Clone)]
pub struct GlobalDefaults {
    values: BTreeMap<ConfigScope, BTreeMap<&'static str, ParamValue>>,
    shell_mode: Option<ShellMode>,
    shell_submenu: Option<bool>,
    shell_video_action: Option<ShellAction>,
    shell_image_action: Option<ShellAction>,
    shell_doc_action: Option<ShellAction>,
    shell_audio_action: Option<ShellAction>,
    eco_on_battery: Option<bool>,
    hw_video_sessions: Option<u8>,
    workers: Option<usize>,
    output_auto_start: Option<bool>,
    output_suffix: Option<String>,
    output_folder: Option<String>,
    output_preserve_timestamps: Option<bool>,
    doc: DocumentMut,
    /// Entries the user wrote that failed validation; saving leaves them alone.
    protected: BTreeSet<(String, String)>,
    /// Text of a file that did not parse, backed up on the next save.
    unparsed: Option<String>,
}

impl Default for GlobalDefaults {
    fn default() -> Self {
        GlobalDefaults {
            values: BTreeMap::new(),
            shell_mode: None,
            shell_submenu: None,
            shell_video_action: None,
            shell_image_action: None,
            shell_doc_action: None,
            shell_audio_action: None,
            eco_on_battery: None,
            hw_video_sessions: None,
            workers: None,
            output_auto_start: None,
            output_suffix: None,
            output_folder: None,
            output_preserve_timestamps: None,
            doc: DocumentMut::new(),
            protected: BTreeSet::new(),
            unparsed: None,
        }
    }
}

impl PartialEq for GlobalDefaults {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
            && self.shell() == other.shell()
            && self.performance() == other.performance()
            && self.output() == other.output()
    }
}

const HEADER: &str = "# Lighter Global Defaults. Edited by the app (Ctrl+, / Cmd+,) and `lighter config`.\n\
                      # Unknown keys and comments are kept. Values that do not validate are ignored.\n\n";

fn toml_value(def: &ParamDef, value: ParamValue) -> Value {
    match value {
        ParamValue::Enum(i) => Value::from(def.option_slugs().get(i as usize).cloned().unwrap_or_default()),
        ParamValue::Number(n) if def.key == "max_size" => Value::from(format!("{n}%")),
        ParamValue::Number(n) => {
            if n.fract() == 0.0 && n.abs() < 9.0e15 {
                Value::from(n as i64)
            } else {
                Value::from(n)
            }
        }
        ParamValue::ByteSize(None) => Value::from("off"),
        ParamValue::ByteSize(Some(b)) => Value::from(exact_size(b)),
        ParamValue::Bool(b) => Value::from(b),
    }
}

/// A size string that parses back to exactly `b`.
fn exact_size(b: u64) -> String {
    for (div, unit) in [(1_000_000_000_000u64, "TB"), (1_000_000_000, "GB"), (1_000_000, "MB"), (1_000, "KB")] {
        if b >= div && b.is_multiple_of(div) {
            return format!("{}{unit}", b / div);
        }
        if b >= div && b.checked_mul(10).is_some_and(|x| x % div == 0) {
            return format!("{}{unit}", b as f64 / div as f64);
        }
    }
    format!("{b}B")
}

fn parse_value(def: &ParamDef, v: &Value) -> Result<ParamValue, String> {
    let checked = match (v, def.kind) {
        (Value::String(s), _) => return def.parse(s.value()).map_err(|e| e.to_string()),
        (Value::Integer(i), ParamKind::Number { .. }) => ParamValue::Number(*i.value() as f64),
        (Value::Float(f), ParamKind::Number { .. }) => ParamValue::Number(*f.value()),
        (Value::Integer(i), ParamKind::ByteSize { .. }) if *i.value() >= 0 => {
            ParamValue::ByteSize(Some(*i.value() as u64))
        }
        (Value::Boolean(b), ParamKind::Bool { .. }) => ParamValue::Bool(*b.value()),
        _ => {
            return Err(format!(
                "invalid value {} for {}: expected {}",
                v.to_string().trim(),
                def.flag_key(),
                expected(def)
            ));
        }
    };
    def.validate(checked).map_err(|e| e.to_string())
}

fn expected(def: &ParamDef) -> String {
    match def.kind {
        ParamKind::Enum { .. } => format!("one of: {}", def.option_slugs().join(", ")),
        ParamKind::Number { min, max, .. } => format!("a number from {min} to {max}"),
        ParamKind::ByteSize { .. } => "a size such as \"500KB\", \"2MB\" or \"off\"".to_owned(),
        ParamKind::Bool { .. } => "true or false".to_owned(),
    }
}

fn is_param_table(name: &str) -> bool {
    !matches!(name, "shell" | "performance" | "output" | "codec")
}

impl GlobalDefaults {
    /// Built-in defaults, no file.
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads `path`. A missing file yields defaults and no issues; a file that cannot be read or
    /// parsed yields defaults and one issue.
    pub fn load(path: &Path, schema: &SchemaDoc) -> (GlobalDefaults, Vec<ConfigIssue>) {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text, schema),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (GlobalDefaults::new(), Vec::new()),
            Err(e) => (
                GlobalDefaults::new(),
                vec![ConfigIssue {
                    severity: Severity::Error,
                    location: path.display().to_string(),
                    message: format!("could not read the file ({e}); using built-in defaults"),
                }],
            ),
        }
    }

    /// Parses TOML text against `schema`.
    pub fn parse(text: &str, schema: &SchemaDoc) -> (GlobalDefaults, Vec<ConfigIssue>) {
        let doc = match text.parse::<DocumentMut>() {
            Ok(doc) => doc,
            Err(e) => {
                let defaults = GlobalDefaults { unparsed: Some(text.to_owned()), ..GlobalDefaults::new() };
                let message = format!("not valid TOML ({}); using built-in defaults", e.to_string().trim());
                return (defaults, vec![ConfigIssue { severity: Severity::Error, location: "file".into(), message }]);
            }
        };
        let mut out = GlobalDefaults { doc, ..GlobalDefaults::new() };
        let mut issues = Vec::new();
        let root = out.doc.as_table().clone();
        for (name, item) in root.iter() {
            match name {
                "shell" => out.read_shell(item, &mut issues),
                "performance" => out.read_performance(item, &mut issues),
                "output" => out.read_output(item, &mut issues),
                "codec" => match item.as_table_like() {
                    Some(codecs) => {
                        for (id, item) in codecs.iter() {
                            match schema.codecs.iter().find(|c| c.id == id) {
                                Some(_) => out.read_scope(ConfigScope::Codec(id.to_owned()), item, schema, &mut issues),
                                None => issues.push(ConfigIssue {
                                    severity: Severity::Warning,
                                    location: format!("[codec.{id}]"),
                                    message: "no codec with this id is installed; kept for when it is".into(),
                                }),
                            }
                        }
                    }
                    None => issues.push(ConfigIssue {
                        severity: Severity::Error,
                        location: "codec".into(),
                        message: "expected a table of codec sections such as [codec.png]".into(),
                    }),
                },
                "all" => out.read_scope(ConfigScope::All, item, schema, &mut issues),
                group => match schema.groups.iter().find(|g| g.id == group) {
                    Some(_) => out.read_scope(ConfigScope::Group(group.to_owned()), item, schema, &mut issues),
                    None => issues.push(ConfigIssue {
                        severity: Severity::Warning,
                        location: format!("[{group}]"),
                        message: "unknown section; kept".into(),
                    }),
                },
            }
        }
        (out, issues)
    }

    fn read_scope(&mut self, scope: ConfigScope, item: &Item, schema: &SchemaDoc, issues: &mut Vec<ConfigIssue>) {
        let Some(table) = item.as_table_like() else {
            issues.push(ConfigIssue {
                severity: Severity::Error,
                location: format!("[{scope}]"),
                message: "expected a section of settings".into(),
            });
            return;
        };
        for (key, item) in table.iter() {
            let location = format!("[{scope}] {key}");
            let Some(def) = find_def(schema, &scope, key) else {
                issues.push(ConfigIssue {
                    severity: Severity::Warning,
                    location,
                    message: "unknown setting; kept".into(),
                });
                continue;
            };
            let parsed = match item.as_value() {
                Some(v) => parse_value(&def, v),
                None => Err(format!("{key} must be a value, not a section")),
            };
            match parsed {
                Ok(value) => {
                    self.values.entry(scope.clone()).or_default().insert(def.key, value);
                }
                Err(message) => {
                    self.protected.insert((scope.to_string(), key.to_owned()));
                    issues.push(ConfigIssue { severity: Severity::Error, location, message });
                }
            }
        }
    }

    fn read_shell(&mut self, item: &Item, issues: &mut Vec<ConfigIssue>) {
        let Some(table) = item.as_table_like() else {
            issues.push(err("shell".into(), "expected a [shell] section"));
            return;
        };
        for (key, item) in table.iter() {
            let location = format!("[shell] {key}");
            let v = item.as_value();
            match key {
                SHELL_MODE => match v.and_then(Value::as_str).and_then(ShellMode::parse) {
                    Some(m) => self.shell_mode = Some(m),
                    None => issues.push(err(location, "expected \"app\" or \"background\"")),
                },
                SHELL_SUBMENU => match v.and_then(Value::as_bool) {
                    Some(b) => self.shell_submenu = Some(b),
                    None => issues.push(err(location, "expected true or false")),
                },
                SHELL_VIDEO_ACTION => {
                    read_shell_action(v, &shell::VIDEO_ACTIONS, &mut self.shell_video_action, location, issues);
                }
                SHELL_IMAGE_ACTION => {
                    read_shell_action(v, &shell::IMAGE_ACTIONS, &mut self.shell_image_action, location, issues);
                }
                SHELL_DOC_ACTION => {
                    read_shell_action(v, &shell::DOC_ACTIONS, &mut self.shell_doc_action, location, issues);
                }
                SHELL_AUDIO_ACTION => {
                    read_shell_action(v, &shell::AUDIO_ACTIONS, &mut self.shell_audio_action, location, issues);
                }
                _ => issues.push(ConfigIssue {
                    severity: Severity::Warning,
                    location,
                    message: "unknown setting; kept".into(),
                }),
            }
        }
    }

    fn read_output(&mut self, item: &Item, issues: &mut Vec<ConfigIssue>) {
        let Some(table) = item.as_table_like() else {
            issues.push(err("output".into(), "expected an [output] section"));
            return;
        };
        for (key, item) in table.iter() {
            let location = format!("[output] {key}");
            let v = item.as_value();
            match key {
                "auto_start" => match v.and_then(Value::as_bool) {
                    Some(b) => self.output_auto_start = Some(b),
                    None => issues.push(err(location, "expected true or false")),
                },
                "suffix" => match v.and_then(Value::as_str).map(validate_suffix) {
                    Some(Ok(s)) => self.output_suffix = Some(s),
                    Some(Err(msg)) => issues.push(err(location, &msg)),
                    None => issues.push(err(location, "expected a string suffix")),
                },
                "folder" => match v.and_then(Value::as_str) {
                    Some(s) => self.output_folder = Some(s.to_owned()),
                    None => issues.push(err(location, "expected a folder path string")),
                },
                "preserve_timestamps" => match v.and_then(Value::as_bool) {
                    Some(b) => self.output_preserve_timestamps = Some(b),
                    None => issues.push(err(location, "expected true or false")),
                },
                _ => issues.push(ConfigIssue {
                    severity: Severity::Warning,
                    location,
                    message: "unknown setting; kept".into(),
                }),
            }
        }
    }

    fn read_performance(&mut self, item: &Item, issues: &mut Vec<ConfigIssue>) {
        let Some(table) = item.as_table_like() else {
            issues.push(err("performance".into(), "expected a [performance] section"));
            return;
        };
        for (key, item) in table.iter() {
            let location = format!("[performance] {key}");
            let v = item.as_value();
            match key {
                "eco_on_battery" => match v.and_then(Value::as_bool) {
                    Some(b) => self.eco_on_battery = Some(b),
                    None => issues.push(err(location, "expected true or false")),
                },
                "hw_video_sessions" => match v.and_then(Value::as_integer) {
                    Some(n @ 1..=4) => self.hw_video_sessions = Some(n as u8),
                    _ => issues.push(err(location, "expected a whole number from 1 to 4")),
                },
                "workers" => match v.and_then(Value::as_integer) {
                    Some(n @ 0..=4096) => self.workers = Some(n as usize),
                    _ => issues.push(err(location, "expected 0 (automatic) or a whole number of workers")),
                },
                _ => issues.push(ConfigIssue {
                    severity: Severity::Warning,
                    location,
                    message: "unknown setting; kept".into(),
                }),
            }
        }
    }

    /// The explicit value at `scope`, if any.
    pub fn get(&self, scope: &ConfigScope, key: &str) -> Option<ParamValue> {
        let key = key.replace('-', "_");
        self.values.get(scope).and_then(|m| m.get(key.as_str())).copied()
    }

    /// Every explicit value, by scope.
    pub fn scopes(&self) -> impl Iterator<Item = (&ConfigScope, &BTreeMap<&'static str, ParamValue>)> {
        self.values.iter()
    }

    /// Sets a value after validating it against `schema`; returns the stored (clamped) value.
    pub fn set(
        &mut self,
        schema: &SchemaDoc,
        scope: &ConfigScope,
        key: &str,
        value: ParamValue,
    ) -> Result<ParamValue, ConfigError> {
        let def = find_def(schema, scope, key)
            .ok_or_else(|| ConfigError::UnknownKey { scope: scope.to_string(), key: key.to_owned() })?;
        let value = def.validate(value).map_err(|e| ConfigError::InvalidValue(e.to_string()))?;
        self.protected.remove(&(scope.to_string(), key.to_owned()));
        self.protected.remove(&(scope.to_string(), def.key.to_owned()));
        self.values.entry(scope.clone()).or_default().insert(def.key, value);
        Ok(value)
    }

    /// Parses user text (`2MB`, `aggressive`, `on`) and sets it.
    pub fn set_text(
        &mut self,
        schema: &SchemaDoc,
        scope: &ConfigScope,
        key: &str,
        text: &str,
    ) -> Result<ParamValue, ConfigError> {
        let def = find_def(schema, scope, key)
            .ok_or_else(|| ConfigError::UnknownKey { scope: scope.to_string(), key: key.to_owned() })?;
        let value = def.parse(text).map_err(|e| ConfigError::InvalidValue(e.to_string()))?;
        self.set(schema, scope, key, value)
    }

    /// Removes one explicit value so it inherits again. Returns true if one was set.
    pub fn reset_key(&mut self, scope: &ConfigScope, key: &str) -> bool {
        let key = key.replace('-', "_");
        let protected = self.protected.remove(&(scope.to_string(), key.clone()));
        let removed = self.values.get_mut(scope).and_then(|m| m.remove(key.as_str())).is_some();
        if protected {
            remove_doc_key(&mut self.doc, scope, &key);
        }
        if self.values.get(scope).is_some_and(BTreeMap::is_empty) {
            self.values.remove(scope);
        }
        removed || protected
    }

    /// Removes every explicit value of a scope.
    pub fn reset_scope(&mut self, scope: &ConfigScope) -> bool {
        let scope_name = scope.to_string();
        let protected: Vec<String> =
            self.protected.iter().filter(|(s, _)| *s == scope_name).map(|(_, k)| k.clone()).collect();
        for key in &protected {
            self.protected.remove(&(scope_name.clone(), key.clone()));
            remove_doc_key(&mut self.doc, scope, key);
        }
        self.values.remove(scope).is_some() || !protected.is_empty()
    }

    pub fn shell(&self) -> ShellSettings {
        let d = ShellSettings::default();
        ShellSettings {
            mode: self.shell_mode.unwrap_or(d.mode),
            submenu: self.shell_submenu.unwrap_or(d.submenu),
            video_action: self.shell_video_action.unwrap_or(d.video_action),
            image_action: self.shell_image_action.unwrap_or(d.image_action),
            doc_action: self.shell_doc_action.unwrap_or(d.doc_action),
            audio_action: self.shell_audio_action.unwrap_or(d.audio_action),
        }
    }

    pub fn set_shell(&mut self, shell: ShellSettings) {
        self.shell_mode = Some(shell.mode);
        self.shell_submenu = Some(shell.submenu);
        self.shell_video_action = Some(shell.video_action);
        self.shell_image_action = Some(shell.image_action);
        self.shell_doc_action = Some(shell.doc_action);
        self.shell_audio_action = Some(shell.audio_action);
    }

    pub fn performance(&self) -> PerformanceSettings {
        let d = PerformanceSettings::default();
        PerformanceSettings {
            eco_on_battery: self.eco_on_battery.unwrap_or(d.eco_on_battery),
            hw_video_sessions: self.hw_video_sessions.unwrap_or(d.hw_video_sessions),
            workers: self.workers.filter(|&w| w > 0).or(d.workers),
        }
    }

    /// Sets performance settings; `hw_video_sessions` is clamped to 1-4.
    pub fn set_performance(&mut self, p: PerformanceSettings) {
        self.eco_on_battery = Some(p.eco_on_battery);
        self.hw_video_sessions = Some(p.hw_video_sessions.clamp(1, 4));
        self.workers = Some(p.workers.unwrap_or(0));
    }

    pub fn output(&self) -> OutputSettings {
        let d = OutputSettings::default();
        OutputSettings {
            auto_start: self.output_auto_start.unwrap_or(d.auto_start),
            suffix: self.output_suffix.clone().unwrap_or(d.suffix),
            folder: self.output_folder.clone().unwrap_or(d.folder),
            preserve_timestamps: self.output_preserve_timestamps.unwrap_or(d.preserve_timestamps),
        }
    }

    pub fn set_output(&mut self, o: OutputSettings) {
        self.output_auto_start = Some(o.auto_start);
        self.output_suffix = Some(o.suffix);
        self.output_folder = Some(o.folder);
        self.output_preserve_timestamps = Some(o.preserve_timestamps);
    }

    /// The document as it will be written, comments and unknown keys included.
    pub fn to_toml_string(&self, schema: &SchemaDoc) -> String {
        let mut doc = self.doc.clone();
        let fresh = doc.as_table().is_empty() && doc.trailing().as_str().is_none_or(str::is_empty);
        self.write_params(&mut doc, schema);
        self.write_misc(&mut doc);
        if fresh { format!("{HEADER}{doc}") } else { doc.to_string() }
    }

    fn write_params(&self, doc: &mut DocumentMut, schema: &SchemaDoc) {
        // Drop managed keys that were reset (present in the file, valid, no longer set).
        let root = doc.as_table_mut();
        let table_names: Vec<String> = root.iter().map(|(k, _)| k.to_owned()).collect();
        for name in table_names {
            if name == "codec" {
                let Some(codecs) = root.get_mut("codec").and_then(Item::as_table_like_mut) else { continue };
                let ids: Vec<String> = codecs.iter().map(|(k, _)| k.to_owned()).collect();
                for id in ids {
                    if schema.codecs.iter().any(|c| c.id == id) {
                        let scope = ConfigScope::Codec(id.clone());
                        if let Some(t) = codecs.get_mut(&id).and_then(Item::as_table_like_mut) {
                            self.prune_reset_keys(t, &scope, schema);
                        }
                    }
                }
            } else if is_param_table(&name) {
                let scope = if name == "all" {
                    ConfigScope::All
                } else if schema.groups.iter().any(|g| g.id == name) {
                    ConfigScope::Group(name.clone())
                } else {
                    continue;
                };
                if let Some(t) = root.get_mut(&name).and_then(Item::as_table_like_mut) {
                    self.prune_reset_keys(t, &scope, schema);
                }
            }
        }
        for (scope, values) in &self.values {
            if values.is_empty() {
                continue;
            }
            let table = scope_table(doc, scope);
            for (key, value) in values {
                let Some(def) = find_def(schema, scope, key) else { continue };
                let existing_key = table.iter().map(|(k, _)| k.to_owned()).find(|k| k.replace('-', "_") == *key);
                let slot = existing_key.unwrap_or_else(|| (*key).to_owned());
                match table.get_mut(&slot) {
                    Some(item) if item.is_value() => {
                        let decor = item.as_value().map(|v| v.decor().clone());
                        let mut v = toml_value(&def, *value);
                        if let Some(d) = decor {
                            *v.decor_mut() = d;
                        }
                        *item = Item::Value(v);
                    }
                    _ => {
                        table.insert(&slot, Item::Value(toml_value(&def, *value)));
                    }
                }
            }
        }
    }

    fn prune_reset_keys(&self, table: &mut dyn TableLike, scope: &ConfigScope, schema: &SchemaDoc) {
        let scope_name = scope.to_string();
        let keys: Vec<String> = table.iter().map(|(k, _)| k.to_owned()).collect();
        for key in keys {
            let Some(def) = find_def(schema, scope, &key) else { continue };
            let explicit = self.values.get(scope).is_some_and(|m| m.contains_key(def.key));
            let protected = self.protected.contains(&(scope_name.clone(), key.clone()));
            if !explicit && !protected {
                table.remove(&key);
            }
        }
    }

    fn write_misc(&self, doc: &mut DocumentMut) {
        let shell_vals: [(&str, Option<Value>); 6] = [
            (SHELL_MODE, self.shell_mode.map(|m| Value::from(m.as_str()))),
            (SHELL_SUBMENU, self.shell_submenu.map(Value::from)),
            (SHELL_VIDEO_ACTION, self.shell_video_action.map(|a| Value::from(a.as_str()))),
            (SHELL_IMAGE_ACTION, self.shell_image_action.map(|a| Value::from(a.as_str()))),
            (SHELL_DOC_ACTION, self.shell_doc_action.map(|a| Value::from(a.as_str()))),
            (SHELL_AUDIO_ACTION, self.shell_audio_action.map(|a| Value::from(a.as_str()))),
        ];
        let perf_vals: [(&str, Option<Value>); 3] = [
            ("eco_on_battery", self.eco_on_battery.map(Value::from)),
            ("hw_video_sessions", self.hw_video_sessions.map(|n| Value::from(n as i64))),
            ("workers", self.workers.map(|n| Value::from(n as i64))),
        ];
        let output_vals: [(&str, Option<Value>); 4] = [
            ("auto_start", self.output_auto_start.map(Value::from)),
            ("suffix", self.output_suffix.as_deref().map(Value::from)),
            ("folder", self.output_folder.as_deref().map(Value::from)),
            ("preserve_timestamps", self.output_preserve_timestamps.map(Value::from)),
        ];
        for (section, vals) in
            [("shell", &shell_vals[..]), ("performance", &perf_vals[..]), ("output", &output_vals[..])]
        {
            if vals.iter().all(|(_, v)| v.is_none()) {
                continue;
            }
            let root = doc.as_table_mut();
            if !root.get(section).is_some_and(Item::is_table_like) {
                root.insert(section, toml_edit::table());
            }
            let Some(t) = root.get_mut(section).and_then(Item::as_table_like_mut) else { continue };
            for (k, v) in vals {
                if let Some(v) = v {
                    match t.get_mut(k) {
                        Some(item) if item.is_value() => {
                            let decor = item.as_value().map(|x| x.decor().clone());
                            let mut v = v.clone();
                            if let Some(d) = decor {
                                *v.decor_mut() = d;
                            }
                            *item = Item::Value(v);
                        }
                        _ => {
                            t.insert(k, Item::Value(v.clone()));
                        }
                    }
                }
            }
        }
    }

    /// Writes the file atomically, creating its directory. A previous file that did not parse is
    /// first copied to `config.toml.broken-<unix time>`.
    pub fn save(&self, path: &Path, schema: &SchemaDoc) -> Result<(), ConfigError> {
        let io = |source| ConfigError::Io { path: path.to_path_buf(), source };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        if let Some(text) = &self.unparsed {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            let mut backup = path.as_os_str().to_owned();
            backup.push(format!(".broken-{stamp}"));
            crate::output::write_atomic(Path::new(&backup), text.as_bytes()).map_err(io)?;
        }
        crate::output::write_atomic(path, self.to_toml_string(schema).as_bytes()).map_err(io)
    }

    /// Re-reads the saved form so a subsequent save does not back up the old broken file again.
    pub fn mark_saved(&mut self, schema: &SchemaDoc) {
        let text = self.to_toml_string(schema);
        if let Ok(doc) = text.parse::<DocumentMut>() {
            self.doc = doc;
            self.unparsed = None;
        }
    }
}

fn read_shell_action(
    v: Option<&Value>,
    opts: &[ShellAction],
    slot: &mut Option<ShellAction>,
    location: String,
    issues: &mut Vec<ConfigIssue>,
) {
    match v.and_then(Value::as_str).and_then(|s| ShellAction::parse_for(opts, s)) {
        Some(action) => *slot = Some(action),
        None => {
            let valid = opts.iter().map(|a| a.as_str()).collect::<Vec<_>>().join(", ");
            issues.push(err(location, &format!("expected one of: {valid}")));
        }
    }
}

fn err(location: String, message: &str) -> ConfigIssue {
    ConfigIssue { severity: Severity::Error, location, message: message.to_owned() }
}

fn scope_table<'a>(doc: &'a mut DocumentMut, scope: &ConfigScope) -> &'a mut dyn TableLike {
    let root = doc.as_table_mut();
    match scope {
        ConfigScope::All | ConfigScope::Group(_) => {
            let name = scope.to_string();
            if !root.get(&name).is_some_and(Item::is_table_like) {
                root.insert(&name, toml_edit::table());
            }
            root.get_mut(&name).and_then(Item::as_table_like_mut).expect("inserted table")
        }
        ConfigScope::Codec(id) => {
            if !root.get("codec").is_some_and(Item::is_table_like) {
                let mut t = toml_edit::Table::new();
                t.set_implicit(true);
                root.insert("codec", Item::Table(t));
            }
            let codecs = root.get_mut("codec").and_then(Item::as_table_like_mut).expect("inserted table");
            if !codecs.get(id).is_some_and(Item::is_table_like) {
                codecs.insert(id, toml_edit::table());
            }
            codecs.get_mut(id).and_then(Item::as_table_like_mut).expect("inserted table")
        }
    }
}

fn remove_doc_key(doc: &mut DocumentMut, scope: &ConfigScope, key: &str) {
    let root = doc.as_table_mut();
    let table = match scope {
        ConfigScope::Codec(id) => root
            .get_mut("codec")
            .and_then(Item::as_table_like_mut)
            .and_then(|c| c.get_mut(id))
            .and_then(Item::as_table_like_mut),
        other => root.get_mut(&other.to_string()).and_then(Item::as_table_like_mut),
    };
    if let Some(t) = table {
        let keys: Vec<String> =
            t.iter().map(|(k, _)| k.to_owned()).filter(|k| k.replace('-', "_") == key.replace('-', "_")).collect();
        for k in keys {
            t.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentage_budget_round_trips_separately_from_bytes() {
        let def = lighter_plugin_sdk::common::MAX_SIZE;
        let value = def.parse("60%").unwrap();
        let written = toml_value(&def, value);
        assert_eq!(written.as_str(), Some("60%"));
        assert_eq!(parse_value(&def, &written).unwrap(), value);
        assert_eq!(parse_value(&def, &Value::from(60)).unwrap(), ParamValue::ByteSize(Some(60)));
    }
    use lighter_registry::{CodecSchema, GroupSchema};

    pub(crate) fn schema() -> SchemaDoc {
        const DPI: ParamDef = ParamDef::new(
            "dpi",
            "DPI",
            ParamKind::Number { min: 36.0, max: 600.0, step: 1.0, default: 150.0, unit: "" },
        );
        const FORMAT: ParamDef = ParamDef::new(
            "format",
            "FORMAT",
            ParamKind::Enum { options: &["Auto", "Keep", "WebP", "AVIF"], default_idx: 0 },
        );
        const LEVEL: ParamDef = ParamDef::new(
            "level",
            "LEVEL",
            ParamKind::Number { min: 0.0, max: 6.0, step: 1.0, default: 2.0, unit: "" },
        );
        const PROGRESSIVE: ParamDef = ParamDef::new("progressive", "PROGRESSIVE", ParamKind::Bool { default: true });
        SchemaDoc {
            common: lighter_plugin_sdk::common::COMMON.to_vec(),
            groups: vec![
                GroupSchema { id: "images", display_name: "Images", params: vec![FORMAT] },
                GroupSchema { id: "docs", display_name: "Docs", params: vec![DPI] },
            ],
            codecs: vec![
                CodecSchema {
                    id: "png",
                    display_name: "PNG",
                    group: "images",
                    extensions: vec!["png"],
                    params: vec![LEVEL],
                },
                CodecSchema {
                    id: "jpeg",
                    display_name: "JPEG",
                    group: "images",
                    extensions: vec!["jpg"],
                    params: vec![PROGRESSIVE],
                },
            ],
        }
    }

    const SAMPLE: &str = r#"# my settings
[all]
intensity = "aggressive" # I like small files
max-size = "2MB"
mystery = 7

[images]
format = "tiff"

[docs]
dpi = 9000

[codec.png]
level = 4

[codec.heic]
quality = 3

[shell]
mode = "slab"

[performance]
hw_video_sessions = 9
workers = 6

[future]
thing = true
"#;

    #[test]
    fn shell_settings_follow_the_sdk_declaration() {
        // The settings UI draws `[shell]` from `common::shell`; the loader must accept exactly
        // its options, in its order, with its defaults.
        let modes = [ShellMode::App, ShellMode::Background];
        assert_eq!(shell::MODE.option_slugs(), modes.map(|m| m.as_str().to_owned()));
        for (index, mode) in modes.into_iter().enumerate() {
            assert_eq!(ShellMode::parse(shell::MODE.option_label(index as u16).unwrap()), Some(mode));
        }
        assert_eq!(ShellMode::parse("slab"), Some(ShellMode::App));
        assert_eq!(ShellMode::parse("instant"), Some(ShellMode::Background));
        assert_eq!(shell::MODE.default_value(), ParamValue::Enum(ShellMode::default() as u16));
        assert_eq!(shell::SUBMENU.default_value(), ParamValue::Bool(ShellSettings::default().submenu));
        for (def, opts) in [
            (shell::VIDEO_ACTION, &shell::VIDEO_ACTIONS[..]),
            (shell::IMAGE_ACTION, &shell::IMAGE_ACTIONS[..]),
            (shell::DOC_ACTION, &shell::DOC_ACTIONS[..]),
            (shell::AUDIO_ACTION, &shell::AUDIO_ACTIONS[..]),
        ] {
            for (index, &action) in opts.iter().enumerate() {
                assert_eq!(
                    ShellAction::parse_for(opts, def.option_label(index as u16).unwrap()),
                    Some(action),
                    "def={} option {index}",
                    def.key
                );
            }
        }
        let (cfg, issues) = GlobalDefaults::parse(
            "[shell]\nmode = \"Background\"\nsubmenu = true\nvideo_action = \"gif\"\n",
            &schema(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            cfg.shell(),
            ShellSettings {
                mode: ShellMode::Background,
                submenu: true,
                video_action: ShellAction::Gif,
                ..ShellSettings::default()
            }
        );
    }

    #[test]
    fn parse_validates_and_reports() {
        let schema = schema();
        let (cfg, issues) = GlobalDefaults::parse(SAMPLE, &schema);
        assert_eq!(cfg.get(&ConfigScope::All, "intensity"), Some(ParamValue::Enum(2)));
        assert_eq!(cfg.get(&ConfigScope::All, "max_size"), Some(ParamValue::ByteSize(Some(2_000_000))));
        assert_eq!(cfg.get(&ConfigScope::Group("images".into()), "format"), None, "invalid value ignored");
        assert_eq!(cfg.get(&ConfigScope::Group("docs".into()), "dpi"), Some(ParamValue::Number(600.0)), "clamped");
        assert_eq!(cfg.get(&ConfigScope::Codec("png".into()), "level"), Some(ParamValue::Number(4.0)));
        assert_eq!(cfg.shell().mode, ShellMode::App);
        assert_eq!(cfg.performance().hw_video_sessions, 2, "out of range ignored");
        assert_eq!(cfg.performance().workers, Some(6));
        let locs: Vec<&str> = issues.iter().map(|i| i.location.as_str()).collect();
        assert!(locs.contains(&"[all] mystery"));
        assert!(locs.contains(&"[images] format"));
        assert!(locs.contains(&"[codec.heic]"));
        assert!(locs.contains(&"[performance] hw_video_sessions"));
        assert!(locs.contains(&"[future]"));
        let fmt = issues.iter().find(|i| i.location == "[images] format").unwrap();
        assert_eq!(fmt.severity, Severity::Error);
        assert!(fmt.message.contains("auto, keep, webp, avif"), "{}", fmt.message);
    }

    #[test]
    fn misshapen_sections_are_reported() {
        let (cfg, issues) = GlobalDefaults::parse("shell = 3\nperformance = \"fast\"\n", &schema());
        assert_eq!(cfg.performance(), PerformanceSettings::default());
        let locs: Vec<&str> = issues.iter().map(|i| i.location.as_str()).collect();
        assert_eq!(locs, ["shell", "performance"]);
        assert!(issues.iter().all(|i| i.severity == Severity::Error));
    }

    #[test]
    fn roundtrip_preserves_unknowns_comments_and_invalid_entries() {
        let schema = schema();
        let (mut cfg, _) = GlobalDefaults::parse(SAMPLE, &schema);
        cfg.set(&schema, &ConfigScope::Group("images".into()), "format", ParamValue::Enum(2)).unwrap();
        cfg.set_text(&schema, &ConfigScope::Codec("jpeg".into()), "progressive", "off").unwrap();
        cfg.reset_key(&ConfigScope::Codec("png".into()), "level");
        let text = cfg.to_toml_string(&schema);
        assert!(text.contains("# my settings"));
        assert!(text.contains("# I like small files"));
        assert!(text.contains("mystery = 7"), "unknown key kept:\n{text}");
        assert!(text.contains("[codec.heic]") && text.contains("quality = 3"), "unknown codec kept");
        assert!(text.contains("[future]"));
        assert!(text.contains("format = \"webp\""));
        assert!(!text.contains("level = 4"), "reset key removed:\n{text}");
        assert!(text.contains("progressive = false"));
        assert!(text.contains("hw_video_sessions = 9"), "invalid entries are left for the user to fix");
        assert!(text.contains("max-size = \"2MB\""), "existing spelling kept");

        let (back, _) = GlobalDefaults::parse(&text, &schema);
        assert_eq!(back.get(&ConfigScope::Group("images".into()), "format"), Some(ParamValue::Enum(2)));
        assert_eq!(back.get(&ConfigScope::Codec("jpeg".into()), "progressive"), Some(ParamValue::Bool(false)));
        assert_eq!(back.get(&ConfigScope::Codec("png".into()), "level"), None);
        assert_eq!(back.get(&ConfigScope::All, "intensity"), Some(ParamValue::Enum(2)));
    }

    #[test]
    fn fresh_file_and_atomic_save() {
        let schema = schema();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let (mut cfg, issues) = GlobalDefaults::load(&path, &schema);
        assert!(issues.is_empty());
        cfg.set(&schema, &ConfigScope::All, "max_size", ParamValue::ByteSize(Some(1_500_000))).unwrap();
        cfg.set(&schema, &ConfigScope::Codec("png".into()), "level", ParamValue::Number(5.0)).unwrap();
        cfg.set_performance(PerformanceSettings { eco_on_battery: false, hw_video_sessions: 7, workers: Some(3) });
        cfg.save(&path, &schema).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Lighter Global Defaults"));
        assert!(text.contains("max_size = \"1.5MB\""), "{text}");
        let (back, issues) = GlobalDefaults::load(&path, &schema);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(back, cfg);
        assert_eq!(back.performance().hw_video_sessions, 4);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["config.toml".to_owned()], "no temp files left behind");
    }

    #[test]
    fn broken_file_is_backed_up_before_replacing() {
        let schema = schema();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[all\nintensity = ").unwrap();
        let (mut cfg, issues) = GlobalDefaults::load(&path, &schema);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].message.contains("not valid TOML"));
        cfg.set(&schema, &ConfigScope::All, "intensity", ParamValue::Enum(0)).unwrap();
        cfg.save(&path, &schema).unwrap();
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n.starts_with("config.toml.broken-")), "{names:?}");
        let (back, issues) = GlobalDefaults::load(&path, &schema);
        assert!(issues.is_empty());
        assert_eq!(back.get(&ConfigScope::All, "intensity"), Some(ParamValue::Enum(0)));
    }

    #[test]
    fn scope_parsing_and_lookup() {
        let schema = schema();
        assert_eq!(ConfigScope::parse("all", &schema), Some(ConfigScope::All));
        assert_eq!(ConfigScope::parse("images", &schema), Some(ConfigScope::Group("images".into())));
        assert_eq!(ConfigScope::parse("codec.png", &schema), Some(ConfigScope::Codec("png".into())));
        assert_eq!(ConfigScope::parse("png", &schema), Some(ConfigScope::Codec("png".into())));
        assert_eq!(ConfigScope::parse("nope", &schema), None);
        assert!(find_def(&schema, &ConfigScope::Group("images".into()), "level").is_some(), "codec params in group");
        assert!(find_def(&schema, &ConfigScope::Codec("png".into()), "format").is_some(), "group params in codec");
        assert!(find_def(&schema, &ConfigScope::All, "dpi").is_none());
        assert!(find_def(&schema, &ConfigScope::Group("docs".into()), "max-size").is_some());
        let mut cfg = GlobalDefaults::new();
        assert!(matches!(
            cfg.set(&schema, &ConfigScope::All, "dpi", ParamValue::Number(1.0)),
            Err(ConfigError::UnknownKey { .. })
        ));
        assert!(matches!(
            cfg.set_text(&schema, &ConfigScope::All, "intensity", "extreme"),
            Err(ConfigError::InvalidValue(_))
        ));
        assert_eq!(exact_size(2_000_000), "2MB");
        assert_eq!(exact_size(1_500_000), "1.5MB");
        assert_eq!(exact_size(1_234_567), "1234567B");
        for b in [1u64, 999, 1000, 1_500, 2_000_000, 1_234_567, 5_000_000_000_000] {
            assert_eq!(lighter_plugin_sdk::bytesize::parse(&exact_size(b)).unwrap(), Some(b));
        }
    }

    #[test]
    fn output_settings_round_trip_and_suffix_validation() {
        let schema = schema();
        let (cfg, issues) = GlobalDefaults::parse("", &schema);
        assert!(issues.is_empty());
        assert_eq!(cfg.output(), OutputSettings::default());
        assert!(!cfg.to_toml_string(&schema).contains("[output]"));

        assert_eq!(validate_suffix("").as_deref(), Ok(""));
        assert_eq!(validate_suffix("_small").as_deref(), Ok("_small"));
        assert_eq!(normalize_name_pattern("{name}.lighter").as_deref(), Ok(".lighter"));
        assert_eq!(normalize_name_pattern("{name}_small").as_deref(), Ok("_small"));
        assert_eq!(normalize_name_pattern("{name}").as_deref(), Ok(""));
        assert_eq!(normalize_name_pattern("small_{name}").as_deref(), Ok("small_{name}"));
        assert_eq!(display_name_pattern(".lighter"), "{name}.lighter");
        assert_eq!(display_name_pattern(""), "{name}");
        assert_eq!(display_name_pattern("small_{name}"), "small_{name}");
        assert!(validate_suffix("../bad").is_err());
        assert!(validate_suffix("a/b").is_err());
        assert!(validate_suffix("a:b").is_err());
        assert!(validate_suffix(&"x".repeat(65)).is_err());

        let (mut cfg, issues) = GlobalDefaults::parse("[output]\nsuffix = \"/bad\"\n", &schema);
        assert_eq!(issues.len(), 1);
        assert_eq!(cfg.output(), OutputSettings::default());

        cfg.set_output(OutputSettings {
            auto_start: false,
            suffix: String::new(),
            folder: "compressed".into(),
            preserve_timestamps: true,
        });
        let text = cfg.to_toml_string(&schema);
        let (back, issues) = GlobalDefaults::parse(&text, &schema);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(back.output(), cfg.output());
    }
}
