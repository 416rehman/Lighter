//! Session and file settings from requests, validated against the registry's schema and applied
//! to core sessions as the smallest set of override changes.
//!
//! The page models the session tier as `all`, groups and codecs (resolution file → codec → group →
//! all → global). The core stores it per group and per codec, so `all` is folded into every group
//! that has the key and does not set it itself. Applying a change touches only the (scope, key)
//! pairs whose value changed, so the core re-runs exactly the files the change affects.

use std::borrow::Cow;
use std::collections::BTreeMap;

use lighter_core::cascade::{Scope, Target};
use lighter_core::files::FileId;
use lighter_core::session::{Engine, Session};
use lighter_plugin_sdk::{ParamDef, ParamValue};
use serde_json::Value;

use crate::error::ApiError;

/// Hidden from clients: results always come back as downloads.
pub(crate) const OUTPUT_KEY: &str = "output";
/// `Beside`: results are written next to the upload in the session's folder and sent from there.
const OUTPUT_BESIDE: ParamValue = ParamValue::Enum(0);

type Values = BTreeMap<&'static str, ParamValue>;

/// The session tier of a request: `{ "all": {…}, "<group>": {…}, "<codec>": {…} }`.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct SessionSettings {
    all: Values,
    groups: BTreeMap<u8, Values>,
    codecs: BTreeMap<u16, Values>,
}

/// What the core's session tier must hold for a [`SessionSettings`].
#[derive(Debug, Default, PartialEq)]
struct Folded {
    groups: BTreeMap<u8, Values>,
    codecs: BTreeMap<u16, Values>,
}

fn scope_of(engine: &Engine, id: &str) -> Option<Scope> {
    if id == "all" {
        return Some(Scope::All);
    }
    let registry = engine.registry();
    registry
        .group_by_id(id)
        .map(|g| Scope::Group(g.index))
        .or_else(|| registry.codec_by_id(id).map(|c| Scope::Codec(c.index)))
}

/// Request JSON scalars as the text `ParamDef::parse` reads: strings as written, numbers in
/// decimal, booleans as on/off, `null` as off.
fn wire_text(v: &Value) -> Option<Cow<'_, str>> {
    match v {
        Value::String(s) => Some(Cow::Borrowed(s)),
        Value::Number(n) => Some(Cow::Owned(n.to_string())),
        Value::Bool(b) => Some(Cow::Borrowed(if *b { "on" } else { "off" })),
        Value::Null => Some(Cow::Borrowed("off")),
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn parse_value(def: &ParamDef, v: &Value) -> Result<ParamValue, String> {
    let text = wire_text(v).ok_or_else(|| format!("expected a string, number or boolean for {}", def.key))?;
    def.parse(&text).map_err(|e| e.to_string())
}

fn hidden_key(key: &str) -> bool {
    key == OUTPUT_KEY
}

impl SessionSettings {
    /// Parses and validates a `config` part or field. Unknown scopes and keys, the hidden
    /// `output` setting and invalid values are `422`.
    pub fn parse(engine: &Engine, json: &Value) -> Result<SessionSettings, ApiError> {
        let obj = json.as_object().ok_or_else(|| {
            ApiError::invalid("config must be a JSON object keyed by scope (all, a group or a codec)")
        })?;
        let mut out = SessionSettings::default();
        for (scope_id, values) in obj {
            let scope = scope_of(engine, scope_id)
                .ok_or_else(|| ApiError::invalid(format!("unknown scope {scope_id:?} in config")))?;
            let values = values
                .as_object()
                .ok_or_else(|| ApiError::invalid(format!("config.{scope_id} must be an object of settings")))?;
            for (key, v) in values {
                let key_norm = key.replace('-', "_");
                if hidden_key(&key_norm) {
                    return Err(ApiError::invalid(
                        "output can't be set over HTTP: the server always sends results back",
                    ));
                }
                let def = engine
                    .params()
                    .def(scope, &key_norm)
                    .ok_or_else(|| ApiError::invalid(format!("{scope_id}.{key} is not a setting")))?;
                let value = parse_value(def, v).map_err(|e| ApiError::invalid(format!("{scope_id}: {e}")))?;
                let map = match scope {
                    Scope::All => &mut out.all,
                    Scope::Group(g) => out.groups.entry(g).or_default(),
                    Scope::Codec(c) => out.codecs.entry(c).or_default(),
                };
                map.insert(def.key, value);
            }
        }
        Ok(out)
    }

    fn fold(&self, engine: &Engine) -> Folded {
        let params = engine.params();
        let mut folded = Folded::default();
        for g in 0..params.group_count() {
            let g = g as u8;
            let mut values = Values::new();
            for def in params.defs(Scope::Group(g)) {
                if def.key == OUTPUT_KEY {
                    values.insert(def.key, OUTPUT_BESIDE);
                } else if let Some(v) =
                    self.groups.get(&g).and_then(|m| m.get(def.key)).or_else(|| self.all.get(def.key))
                {
                    values.insert(def.key, *v);
                }
            }
            folded.groups.insert(g, values);
        }
        folded.codecs = self.codecs.clone();
        folded
    }

    /// Brings the core's session tier from `old` (`None`: nothing applied yet) to `self`.
    pub fn apply(&self, engine: &Engine, core: &Session, old: Option<&SessionSettings>) -> Result<(), ApiError> {
        let new = self.fold(engine);
        let old = old.map(|o| o.fold(engine)).unwrap_or_default();
        let empty = Values::new();
        for (&g, values) in &new.groups {
            sync(core, Target::Session(Scope::Group(g)), old.groups.get(&g).unwrap_or(&empty), values)?;
        }
        let codecs: std::collections::BTreeSet<u16> = new.codecs.keys().chain(old.codecs.keys()).copied().collect();
        for c in codecs {
            let target = Target::Session(Scope::Codec(c));
            sync(core, target, old.codecs.get(&c).unwrap_or(&empty), new.codecs.get(&c).unwrap_or(&empty))?;
        }
        Ok(())
    }
}

fn sync(core: &Session, target: Target, old: &Values, new: &Values) -> Result<(), ApiError> {
    for (key, value) in new {
        if old.get(key) != Some(value) {
            core.set_override(target, key, *value).map_err(|e| ApiError::invalid(e.to_string()))?;
        }
    }
    for key in old.keys() {
        if !new.contains_key(key) {
            core.reset_override(target, Some(*key));
        }
    }
    Ok(())
}

/// Per-file overrides of a request (`{ "<index>": { "max_size": "1000000" } }`), kept as text
/// until the file's codec is known.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct FileOverrides(BTreeMap<u32, BTreeMap<String, String>>);

impl FileOverrides {
    /// Validates keys and values against every scope that defines them (the file's codec is not
    /// known before its header is read).
    pub fn parse(engine: &Engine, json: &Value) -> Result<FileOverrides, ApiError> {
        let obj =
            json.as_object().ok_or_else(|| ApiError::invalid("overrides must be a JSON object keyed by file index"))?;
        let params = engine.params();
        let scopes: Vec<Scope> = std::iter::once(Scope::All)
            .chain((0..params.group_count()).map(|g| Scope::Group(g as u8)))
            .chain((0..params.codec_count()).map(|c| Scope::Codec(c as u16)))
            .collect();
        let mut out = FileOverrides::default();
        for (index, values) in obj {
            let i: u32 =
                index.parse().map_err(|_| ApiError::invalid(format!("overrides key {index:?} is not a file index")))?;
            let values = values
                .as_object()
                .ok_or_else(|| ApiError::invalid(format!("overrides.{index} must be an object of settings")))?;
            let mut file = BTreeMap::new();
            for (key, v) in values {
                let key_norm = key.replace('-', "_");
                if hidden_key(&key_norm) {
                    return Err(ApiError::invalid(
                        "output can't be set over HTTP: the server always sends results back",
                    ));
                }
                let defs: Vec<&ParamDef> = scopes.iter().filter_map(|&s| params.def(s, &key_norm)).collect();
                if defs.is_empty() {
                    return Err(ApiError::invalid(format!("overrides.{index}.{key} is not a setting")));
                }
                let mut last_error = String::new();
                if !defs.iter().any(|d| match parse_value(d, v) {
                    Ok(_) => true,
                    Err(e) => {
                        last_error = e;
                        false
                    }
                }) {
                    return Err(ApiError::invalid(format!("overrides.{index}: {last_error}")));
                }
                let text = wire_text(v).map(Cow::into_owned).unwrap_or_default();
                file.insert(key_norm, text);
            }
            if !file.is_empty() {
                out.0.insert(i, file);
            }
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn max_index(&self) -> Option<u32> {
        self.0.keys().next_back().copied()
    }

    pub fn get(&self, index: u32) -> Option<&BTreeMap<String, String>> {
        self.0.get(&index)
    }

    pub fn set(&mut self, index: u32, values: Option<BTreeMap<String, String>>) {
        match values {
            Some(v) if !v.is_empty() => {
                self.0.insert(index, v);
            }
            _ => {
                self.0.remove(&index);
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (u32, &BTreeMap<String, String>)> {
        self.0.iter().map(|(&i, v)| (i, v))
    }
}

/// Brings one file's override tier from `old` to `new`. Settings that do not apply to the file's
/// actual format (the client guessed from the extension) are skipped.
pub(crate) fn apply_file(
    core: &Session,
    file: FileId,
    old: Option<&BTreeMap<String, String>>,
    new: Option<&BTreeMap<String, String>>,
) {
    let Some(info) = core.file(file) else { return };
    let Some(group) = info.group else { return };
    let target = Target::File { file, group, codec: info.codec };
    let empty = BTreeMap::new();
    let (old, new) = (old.unwrap_or(&empty), new.unwrap_or(&empty));
    for (key, text) in new {
        if old.get(key) != Some(text)
            && let Err(e) = core.set_override_text(target, key, text)
        {
            tracing::debug!(file = file.0, key = %key, error = %e, "override does not apply to this file");
        }
    }
    for key in old.keys() {
        if !new.contains_key(key) {
            core.reset_override(target, Some(key.as_str()));
        }
    }
}
