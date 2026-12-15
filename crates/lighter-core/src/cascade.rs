//! The 3-tier configuration cascade:
//!
//! ```text
//! effective(key) = file_override[file][key]
//!   .or(session_override[codec_id][key])
//!   .or(session_override[group_id][key])
//!   .or(global[codec_id][key])
//!   .or(global[group_id][key])
//!   .or(global["all"][key])
//!   .or(param_def.default)
//! ```
//!
//! Resolution is cheap at 1,000,000 files: a file without its own overrides shares one
//! memoized [`ResolvedConfig`] per `(group, codec)` pair, invalidated whenever any tier changes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lighter_plugin_sdk::{ParamDef, ParamValue, ResolvedConfig, common};
use lighter_registry::Registry;

use crate::config::{ConfigScope, GlobalDefaults};
use crate::files::FileId;
use crate::session::ExportPlan;

/// A group or codec scope, by registry index. `All` is the global `[all]` table; in the
/// session tier it fans out to every group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    All,
    Group(u8),
    Codec(u16),
}

/// Which tier supplied a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tier {
    File,
    Session,
    Global,
    Default,
}

/// Where an effective value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Origin {
    pub tier: Tier,
    /// The scope inside the session/global tier; `None` for file overrides and defaults.
    pub scope: Option<Scope>,
}

/// The compartment a value is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum View {
    /// GLOBAL DEFAULTS with a tab selected.
    Global(Scope),
    /// SESSION · {GROUP} (or a codec chip from the filter row; `All` after Ctrl+A).
    Session(Scope),
    /// FILE · {name}.
    File { file: FileId, group: u8, codec: Option<u16> },
}

/// An effective value and whether the view itself sets it (primary ink + `•`) or inherits it
/// (muted ink).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lookup {
    pub def: ParamDef,
    pub value: ParamValue,
    pub origin: Origin,
    pub explicit: bool,
}

/// Where an override is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    Session(Scope),
    File { file: FileId, group: u8, codec: Option<u16> },
}

/// A rejected override.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CascadeError {
    #[error("{key:?} is not a setting of {scope}")]
    UnknownKey { scope: String, key: String },
    #[error("{0}")]
    Invalid(#[from] lighter_plugin_sdk::ParseParamError),
    #[error("unknown group or codec index in {0:?}")]
    UnknownScope(Scope),
}

type Overrides = Vec<(&'static str, ParamValue)>;

fn get(o: &Overrides, key: &str) -> Option<ParamValue> {
    o.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn put(o: &mut Overrides, key: &'static str, value: ParamValue) {
    match o.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => o.push((key, value)),
    }
}

fn remove(o: &mut Overrides, key: &str) -> bool {
    let before = o.len();
    o.retain(|(k, _)| *k != key);
    o.len() != before
}

fn push_unique(defs: &mut Vec<ParamDef>, params: &[ParamDef]) {
    for p in params {
        if !defs.iter().any(|d| d.key == p.key) {
            defs.push(*p);
        }
    }
}

/// Parameter definitions per scope, built once per registry.
#[derive(Debug)]
pub struct ParamIndex {
    common: Vec<ParamDef>,
    /// Group scope: common, the group's own params, then params of the group's codecs.
    group_defs: Vec<Vec<ParamDef>>,
    /// Codec scope: common, the codec's params, then its group's params.
    codec_defs: Vec<Vec<ParamDef>>,
    codec_group: Vec<u8>,
    group_ids: Vec<&'static str>,
    codec_ids: Vec<&'static str>,
}

impl ParamIndex {
    pub fn new(registry: &Registry) -> Self {
        let common = common::COMMON.to_vec();
        let mut group_defs: Vec<Vec<ParamDef>> = registry
            .groups()
            .iter()
            .map(|g| {
                let mut d = common.clone();
                push_unique(&mut d, g.schema);
                d
            })
            .collect();
        let mut codec_defs = Vec::with_capacity(registry.codecs().len());
        let mut codec_group = Vec::with_capacity(registry.codecs().len());
        for c in registry.codecs() {
            let mut d = common.clone();
            push_unique(&mut d, c.plugin.config_schema());
            if let Some(g) = registry.group(c.group) {
                push_unique(&mut d, g.schema);
            }
            if let Some(gd) = group_defs.get_mut(c.group as usize) {
                push_unique(gd, c.plugin.config_schema());
            }
            codec_defs.push(d);
            codec_group.push(c.group);
        }
        ParamIndex {
            common,
            group_defs,
            codec_defs,
            codec_group,
            group_ids: registry.groups().iter().map(|g| g.id).collect(),
            codec_ids: registry.codecs().iter().map(|c| c.plugin.id()).collect(),
        }
    }

    /// Parameters shown for a scope, in compartment order.
    pub fn defs(&self, scope: Scope) -> &[ParamDef] {
        match scope {
            Scope::All => &self.common,
            Scope::Group(g) => self.group_defs.get(g as usize).map_or(&self.common, Vec::as_slice),
            Scope::Codec(c) => self.codec_defs.get(c as usize).map_or(&self.common, Vec::as_slice),
        }
    }

    pub fn def(&self, scope: Scope, key: &str) -> Option<&ParamDef> {
        let key = key.replace('-', "_");
        self.defs(scope).iter().find(|d| d.key == key)
    }

    pub fn codec_group(&self, codec: u16) -> Option<u8> {
        self.codec_group.get(codec as usize).copied()
    }

    pub fn group_count(&self) -> usize {
        self.group_ids.len()
    }

    pub fn codec_count(&self) -> usize {
        self.codec_ids.len()
    }

    fn scope_name(&self, scope: Scope) -> String {
        match scope {
            Scope::All => "all".into(),
            Scope::Group(g) => self.group_ids.get(g as usize).copied().unwrap_or("?").into(),
            Scope::Codec(c) => format!("codec.{}", self.codec_ids.get(c as usize).copied().unwrap_or("?")),
        }
    }

    fn valid_scope(&self, scope: Scope) -> bool {
        match scope {
            Scope::All => true,
            Scope::Group(g) => (g as usize) < self.group_ids.len(),
            Scope::Codec(c) => (c as usize) < self.codec_ids.len(),
        }
    }

    /// Converts a Global Defaults scope to an index scope (unknown ids → `None`).
    pub fn scope_of(&self, scope: &ConfigScope) -> Option<Scope> {
        match scope {
            ConfigScope::All => Some(Scope::All),
            ConfigScope::Group(g) => self.group_ids.iter().position(|id| id == g).map(|i| Scope::Group(i as u8)),
            ConfigScope::Codec(c) => self.codec_ids.iter().position(|id| id == c).map(|i| Scope::Codec(i as u16)),
        }
    }

    /// Converts an index scope to a Global Defaults scope.
    pub fn config_scope(&self, scope: Scope) -> Option<ConfigScope> {
        match scope {
            Scope::All => Some(ConfigScope::All),
            Scope::Group(g) => self.group_ids.get(g as usize).map(|id| ConfigScope::Group((*id).to_owned())),
            Scope::Codec(c) => self.codec_ids.get(c as usize).map(|id| ConfigScope::Codec((*id).to_owned())),
        }
    }
}

/// Tier 1 by registry index.
#[derive(Debug, Default)]
struct GlobalLayer {
    all: Overrides,
    groups: Vec<Overrides>,
    codecs: Vec<Overrides>,
}

impl GlobalLayer {
    fn new(index: &ParamIndex, global: &GlobalDefaults) -> Self {
        let mut layer = GlobalLayer {
            all: Vec::new(),
            groups: vec![Vec::new(); index.group_count()],
            codecs: vec![Vec::new(); index.codec_count()],
        };
        for (scope, values) in global.scopes() {
            let Some(s) = index.scope_of(scope) else { continue };
            let slot = match s {
                Scope::All => &mut layer.all,
                Scope::Group(g) => &mut layer.groups[g as usize],
                Scope::Codec(c) => &mut layer.codecs[c as usize],
            };
            for (key, value) in values {
                if let Some(def) = index.def(s, key) {
                    put(slot, def.key, *value);
                }
            }
        }
        layer
    }
}

/// One session's cascade: Global Defaults (shared snapshot), session overrides, file overrides.
#[derive(Debug)]
pub struct Cascade {
    index: Arc<ParamIndex>,
    global: Arc<GlobalLayer>,
    session_groups: Vec<Overrides>,
    session_codecs: Vec<Overrides>,
    files: HashMap<u32, Overrides>,
    /// Only files with ordered, multi-step exports need a plan in addition to scalar settings.
    pub(crate) exports: HashMap<FileId, Arc<dyn ExportPlan>>,
    memo: Mutex<HashMap<(u8, u16), Arc<ResolvedConfig>>>,
}

const NO_CODEC_KEY: u16 = u16::MAX;

impl Clone for Cascade {
    fn clone(&self) -> Self {
        Self {
            index: Arc::clone(&self.index),
            global: Arc::clone(&self.global),
            session_groups: self.session_groups.clone(),
            session_codecs: self.session_codecs.clone(),
            files: self.files.clone(),
            exports: self.exports.clone(),
            memo: Mutex::default(),
        }
    }
}

impl Cascade {
    pub(crate) fn same_overrides(&self, other: &Self) -> bool {
        self.session_groups == other.session_groups
            && self.session_codecs == other.session_codecs
            && self.files == other.files
            && self.exports.len() == other.exports.len()
            && self.exports.keys().all(|&id| self.same_export(other, id))
    }

    pub(crate) fn same_export(&self, other: &Self, id: FileId) -> bool {
        match (self.exports.get(&id), other.exports.get(&id)) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    pub(crate) fn overridden_files(&self) -> impl Iterator<Item = FileId> + '_ {
        self.files.keys().copied().map(FileId).chain(self.exports.keys().copied())
    }

    pub(crate) fn inherit_globals(&mut self, source: &Self) {
        self.global = Arc::clone(&source.global);
        self.invalidate();
    }

    pub fn new(index: Arc<ParamIndex>, global: &GlobalDefaults) -> Self {
        let layer = Arc::new(GlobalLayer::new(&index, global));
        Cascade {
            session_groups: vec![Vec::new(); index.group_count()],
            session_codecs: vec![Vec::new(); index.codec_count()],
            index,
            global: layer,
            files: HashMap::new(),
            exports: HashMap::new(),
            memo: Mutex::new(HashMap::new()),
        }
    }

    pub fn index(&self) -> &Arc<ParamIndex> {
        &self.index
    }

    fn invalidate(&self) {
        self.memo.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// After a change at `target`. The memo only holds files without overrides of their own, so
    /// per-file changes leave it valid.
    fn changed(&self, target: Target) {
        if !matches!(target, Target::File { .. }) {
            self.invalidate();
        }
    }

    /// Replaces tier 1 (after Global Defaults changed).
    pub fn set_global(&mut self, global: &GlobalDefaults) {
        self.global = Arc::new(GlobalLayer::new(&self.index, global));
        self.invalidate();
    }

    fn def_for(&self, target: Target, key: &str) -> Result<ParamDef, CascadeError> {
        let scope = match target {
            Target::Session(s) => s,
            Target::File { group, codec, .. } => codec.map_or(Scope::Group(group), Scope::Codec),
        };
        if !self.index.valid_scope(scope) {
            return Err(CascadeError::UnknownScope(scope));
        }
        self.index
            .def(scope, key)
            .copied()
            .ok_or_else(|| CascadeError::UnknownKey { scope: self.index.scope_name(scope), key: key.to_owned() })
    }

    /// Writes an override (validated and clamped); returns the stored value.
    pub fn set(&mut self, target: Target, key: &str, value: ParamValue) -> Result<ParamValue, CascadeError> {
        let def = self.def_for(target, key)?;
        let value = def.validate(value)?;
        match target {
            Target::Session(Scope::All) => {
                for (g, defs) in self.index.group_defs.iter().enumerate() {
                    if defs.iter().any(|d| d.key == def.key) {
                        put(&mut self.session_groups[g], def.key, value);
                    }
                }
            }
            Target::Session(Scope::Group(g)) => put(&mut self.session_groups[g as usize], def.key, value),
            Target::Session(Scope::Codec(c)) => put(&mut self.session_codecs[c as usize], def.key, value),
            Target::File { file, .. } => put(self.files.entry(file.0).or_default(), def.key, value),
        }
        self.changed(target);
        Ok(value)
    }

    /// Parses user text against the target's definition, then [`Cascade::set`]s it.
    pub fn set_text(&mut self, target: Target, key: &str, text: &str) -> Result<ParamValue, CascadeError> {
        let def = self.def_for(target, key)?;
        let value = def.parse(text)?;
        self.set(target, key, value)
    }

    /// Clears one key at the target (`Inherit` on a single control). True if something changed.
    pub fn reset_key(&mut self, target: Target, key: &str) -> bool {
        let key = key.replace('-', "_");
        let changed = match target {
            Target::Session(Scope::All) => {
                let mut any = false;
                for o in self.session_groups.iter_mut().chain(self.session_codecs.iter_mut()) {
                    any |= remove(o, &key);
                }
                any
            }
            Target::Session(Scope::Group(g)) => {
                self.session_groups.get_mut(g as usize).is_some_and(|o| remove(o, &key))
            }
            Target::Session(Scope::Codec(c)) => {
                self.session_codecs.get_mut(c as usize).is_some_and(|o| remove(o, &key))
            }
            Target::File { file, .. } => {
                let changed = self.files.get_mut(&file.0).is_some_and(|o| remove(o, &key));
                if self.files.get(&file.0).is_some_and(Vec::is_empty) {
                    self.files.remove(&file.0);
                }
                changed
            }
        };
        if changed {
            self.changed(target);
        }
        changed
    }

    /// Clears every override at the target (`Reset` / `Inherit`). True if something changed.
    pub fn reset(&mut self, target: Target) -> bool {
        let changed = match target {
            Target::Session(Scope::All) => {
                let any = self.session_groups.iter().chain(&self.session_codecs).any(|o| !o.is_empty());
                self.session_groups.iter_mut().chain(self.session_codecs.iter_mut()).for_each(Vec::clear);
                any
            }
            Target::Session(Scope::Group(g)) => self.session_groups.get_mut(g as usize).is_some_and(|o| {
                let any = !o.is_empty();
                o.clear();
                any
            }),
            Target::Session(Scope::Codec(c)) => self.session_codecs.get_mut(c as usize).is_some_and(|o| {
                let any = !o.is_empty();
                o.clear();
                any
            }),
            Target::File { file, .. } => {
                let plan = self.exports.remove(&file);
                self.files.remove(&file.0).is_some() || plan.is_some()
            }
        };
        if changed {
            self.changed(target);
        }
        changed
    }

    /// Forgets a file's overrides (file removed from the session).
    pub fn forget_file(&mut self, file: FileId) {
        self.files.remove(&file.0);
        self.exports.remove(&file);
    }

    pub fn has_file_overrides(&self, file: FileId) -> bool {
        self.exports.contains_key(&file) || self.files.get(&file.0).is_some_and(|o| !o.is_empty())
    }

    /// True when the view's own tier and scope holds any override (enables Reset/Inherit).
    pub fn has_overrides(&self, view: View) -> bool {
        match view {
            View::Global(Scope::All) => !self.global.all.is_empty(),
            View::Global(Scope::Group(g)) => self.global.groups.get(g as usize).is_some_and(|o| !o.is_empty()),
            View::Global(Scope::Codec(c)) => self.global.codecs.get(c as usize).is_some_and(|o| !o.is_empty()),
            View::Session(Scope::All) => self.session_groups.iter().chain(&self.session_codecs).any(|o| !o.is_empty()),
            View::Session(Scope::Group(g)) => self.session_groups.get(g as usize).is_some_and(|o| !o.is_empty()),
            View::Session(Scope::Codec(c)) => self.session_codecs.get(c as usize).is_some_and(|o| !o.is_empty()),
            View::File { file, .. } => self.has_file_overrides(file),
        }
    }

    /// Session-tier overrides of one scope (for band pips and the CLI's summary).
    pub fn session_overrides(&self, scope: Scope) -> Vec<(&'static str, ParamValue)> {
        match scope {
            Scope::All => Vec::new(),
            Scope::Group(g) => self.session_groups.get(g as usize).cloned().unwrap_or_default(),
            Scope::Codec(c) => self.session_codecs.get(c as usize).cloned().unwrap_or_default(),
        }
    }

    /// Overrides of one file.
    pub fn file_overrides(&self, file: FileId) -> Vec<(&'static str, ParamValue)> {
        self.files.get(&file.0).cloned().unwrap_or_default()
    }

    /// The chain of (origin, overrides) consulted for `view`, most specific first.
    fn chain(&self, view: View) -> Vec<(Origin, &Overrides)> {
        let g = Tier::Global;
        let s = Tier::Session;
        let at = |tier, scope| Origin { tier, scope: Some(scope) };
        let mut chain: Vec<(Origin, &Overrides)> = Vec::with_capacity(6);
        let (file, session_codec, session_group, codec, group) = match view {
            View::Global(Scope::All) | View::Session(Scope::All) => (None, false, false, None, None),
            View::Global(Scope::Group(gi)) => (None, false, false, None, Some(gi)),
            View::Global(Scope::Codec(c)) => (None, false, false, Some(c), self.index.codec_group(c)),
            View::Session(Scope::Group(gi)) => (None, false, true, None, Some(gi)),
            View::Session(Scope::Codec(c)) => (None, true, true, Some(c), self.index.codec_group(c)),
            View::File { file, group, codec } => (Some(file), true, true, codec, Some(group)),
        };
        if let Some(f) = file.and_then(|f| self.files.get(&f.0)) {
            chain.push((Origin { tier: Tier::File, scope: None }, f));
        }
        if session_codec && let Some(c) = codec.and_then(|c| self.session_codecs.get(c as usize)) {
            chain.push((at(s, Scope::Codec(codec.unwrap_or_default())), c));
        }
        if session_group && let Some(o) = group.and_then(|gi| self.session_groups.get(gi as usize)) {
            chain.push((at(s, Scope::Group(group.unwrap_or_default())), o));
        }
        if let Some(o) = codec.and_then(|c| self.global.codecs.get(c as usize)) {
            chain.push((at(g, Scope::Codec(codec.unwrap_or_default())), o));
        }
        if let Some(o) = group.and_then(|gi| self.global.groups.get(gi as usize)) {
            chain.push((at(g, Scope::Group(group.unwrap_or_default())), o));
        }
        chain.push((at(g, Scope::All), &self.global.all));
        chain
    }

    fn own_origin(view: View) -> Origin {
        match view {
            View::Global(scope) => Origin { tier: Tier::Global, scope: Some(scope) },
            View::Session(scope) => Origin { tier: Tier::Session, scope: Some(scope) },
            View::File { .. } => Origin { tier: Tier::File, scope: None },
        }
    }

    fn view_scope(view: View) -> Scope {
        match view {
            View::Global(s) | View::Session(s) => s,
            View::File { group, codec, .. } => codec.map_or(Scope::Group(group), Scope::Codec),
        }
    }

    /// The effective value of `key` in `view` and where it came from.
    pub fn lookup(&self, view: View, key: &str) -> Option<Lookup> {
        let def = *self.index.def(Self::view_scope(view), key)?;
        if let View::Session(Scope::All) = view {
            // After Ctrl+A every group holds the same session value; show it as explicit then.
            let mut values = self
                .index
                .group_defs
                .iter()
                .enumerate()
                .filter(|(_, defs)| defs.iter().any(|d| d.key == def.key))
                .map(|(gi, _)| get(&self.session_groups[gi], def.key));
            if let Some(Some(first)) = values.next()
                && values.all(|v| v == Some(first))
            {
                let origin = Origin { tier: Tier::Session, scope: Some(Scope::All) };
                return Some(Lookup { def, value: first, origin, explicit: true });
            }
        }
        let own = Self::own_origin(view);
        for (origin, overrides) in self.chain(view) {
            if let Some(v) = get(overrides, def.key).and_then(|v| def.validate(v).ok()) {
                return Some(Lookup { def, value: v, origin, explicit: origin == own });
            }
        }
        Some(Lookup {
            def,
            value: def.default_value(),
            origin: Origin { tier: Tier::Default, scope: None },
            explicit: false,
        })
    }

    /// Every parameter of a view with its effective value, in compartment order.
    pub fn lookup_all(&self, view: View) -> Vec<Lookup> {
        self.index.defs(Self::view_scope(view)).iter().filter_map(|d| self.lookup(view, d.key)).collect()
    }

    /// The effective configuration for one file.
    pub fn resolve(&self, file: FileId, group: u8, codec: Option<u16>) -> Arc<ResolvedConfig> {
        if !self.has_file_overrides(file) {
            let key = (group, codec.unwrap_or(NO_CODEC_KEY));
            let mut memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = memo.get(&key) {
                return Arc::clone(hit);
            }
            let resolved = Arc::new(self.compute(View::File { file, group, codec }));
            memo.insert(key, Arc::clone(&resolved));
            return resolved;
        }
        Arc::new(self.compute(View::File { file, group, codec }))
    }

    fn compute(&self, view: View) -> ResolvedConfig {
        let chain = self.chain(view);
        let mut out = ResolvedConfig::new();
        for def in self.index.defs(Self::view_scope(view)) {
            // A value from any tier counts as chosen, even one equal to the default; only keys no
            // tier sets carry the declared default (`ResolvedConfig::is_explicit`).
            match chain.iter().find_map(|(_, o)| get(o, def.key).and_then(|v| def.validate(v).ok())) {
                Some(value) => out.set(def.key, value),
                None => out.set_default(def.key, def.default_value()),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::common::{INTENSITY, MAX_SIZE, METADATA};

    fn index() -> Arc<ParamIndex> {
        // Two groups and two codecs without needing a registry: built by hand.
        const LEVEL: ParamDef = ParamDef::new(
            "level",
            "LEVEL",
            lighter_plugin_sdk::ParamKind::Number { min: 0.0, max: 6.0, step: 1.0, default: 2.0, unit: "" },
        );
        let common = common::COMMON.to_vec();
        let mut images = common.clone();
        push_unique(&mut images, &[LEVEL]);
        let docs = common.clone();
        let mut png = common.clone();
        push_unique(&mut png, &[LEVEL]);
        let jpeg = common.clone();
        Arc::new(ParamIndex {
            common,
            group_defs: vec![images, docs],
            codec_defs: vec![png, jpeg],
            codec_group: vec![0, 0],
            group_ids: vec!["images", "docs"],
            codec_ids: vec!["png", "jpeg"],
        })
    }

    const F: FileId = FileId(7);
    const FV: View = View::File { file: F, group: 0, codec: Some(0) };
    const FT: Target = Target::File { file: F, group: 0, codec: Some(0) };

    fn global(pairs: &[(ConfigScope, &str, ParamValue)]) -> GlobalDefaults {
        let schema = lighter_registry::SchemaDoc {
            common: common::COMMON.to_vec(),
            groups: vec![
                lighter_registry::GroupSchema { id: "images", display_name: "Images", params: vec![] },
                lighter_registry::GroupSchema { id: "docs", display_name: "Docs", params: vec![] },
            ],
            codecs: vec![
                lighter_registry::CodecSchema {
                    id: "png",
                    display_name: "PNG",
                    group: "images",
                    extensions: vec![],
                    params: vec![],
                },
                lighter_registry::CodecSchema {
                    id: "jpeg",
                    display_name: "JPEG",
                    group: "images",
                    extensions: vec![],
                    params: vec![],
                },
            ],
        };
        let mut g = GlobalDefaults::new();
        for (scope, key, value) in pairs {
            g.set(&schema, scope, key, *value).unwrap();
        }
        g
    }

    fn intensity(c: &Cascade, view: View) -> (ParamValue, Origin, bool) {
        let l = c.lookup(view, "intensity").unwrap();
        (l.value, l.origin, l.explicit)
    }

    #[test]
    fn precedence_matrix() {
        // Each tier sets a distinct value; peel them off from most to least specific.
        let all = ConfigScope::All;
        let images = ConfigScope::Group("images".into());
        let png = ConfigScope::Codec("png".into());
        let e = ParamValue::Enum;
        let mut c = Cascade::new(
            index(),
            &global(&[(all, "intensity", e(0)), (images, "intensity", e(1)), (png, "intensity", e(2))]),
        );
        c.set(Target::Session(Scope::Group(0)), "intensity", e(0)).unwrap();
        c.set(Target::Session(Scope::Codec(0)), "intensity", e(1)).unwrap();
        c.set(FT, "intensity", e(2)).unwrap();

        let steps: [(Tier, Option<Scope>, ParamValue); 7] = [
            (Tier::File, None, e(2)),
            (Tier::Session, Some(Scope::Codec(0)), e(1)),
            (Tier::Session, Some(Scope::Group(0)), e(0)),
            (Tier::Global, Some(Scope::Codec(0)), e(2)),
            (Tier::Global, Some(Scope::Group(0)), e(1)),
            (Tier::Global, Some(Scope::All), e(0)),
            (Tier::Default, None, INTENSITY.default_value()),
        ];
        let peel: [&dyn Fn(&mut Cascade); 6] = [
            &|c| assert!(c.reset(FT)),
            &|c| assert!(c.reset(Target::Session(Scope::Codec(0)))),
            &|c| assert!(c.reset(Target::Session(Scope::Group(0)))),
            &|c| {
                c.set_global(&global(&[
                    (ConfigScope::All, "intensity", e(0)),
                    (ConfigScope::Group("images".into()), "intensity", e(1)),
                ]))
            },
            &|c| c.set_global(&global(&[(ConfigScope::All, "intensity", e(0))])),
            &|c| c.set_global(&global(&[])),
        ];
        for (i, (tier, scope, value)) in steps.iter().enumerate() {
            let (v, origin, explicit) = intensity(&c, FV);
            assert_eq!((v, origin.tier, origin.scope), (*value, *tier, *scope), "step {i}");
            assert_eq!(explicit, *tier == Tier::File, "file view is explicit only for file overrides (step {i})");
            let resolved = c.resolve(F, 0, Some(0));
            assert_eq!(resolved.value(&INTENSITY), *value, "resolve agrees with lookup (step {i})");
            assert_eq!(resolved.is_explicit("intensity"), *tier != Tier::Default, "codecs see who chose it (step {i})");
            if let Some(p) = peel.get(i) {
                p(&mut c);
            }
        }
    }

    #[test]
    fn codec_beats_group_and_views_report_their_own_tier() {
        let mut c = Cascade::new(
            index(),
            &global(&[(ConfigScope::Group("images".into()), "max_size", ParamValue::ByteSize(Some(5)))]),
        );
        c.set(Target::Session(Scope::Group(0)), "max_size", ParamValue::ByteSize(Some(1000))).unwrap();
        c.set(Target::Session(Scope::Codec(1)), "max_size", ParamValue::ByteSize(Some(2000))).unwrap();
        let jpeg = View::File { file: FileId(1), group: 0, codec: Some(1) };
        let png = View::File { file: FileId(2), group: 0, codec: Some(0) };
        assert_eq!(c.lookup(jpeg, "max_size").unwrap().value, ParamValue::ByteSize(Some(2000)));
        assert_eq!(c.lookup(png, "max_size").unwrap().value, ParamValue::ByteSize(Some(1000)));
        let s = c.lookup(View::Session(Scope::Group(0)), "max_size").unwrap();
        assert!(s.explicit);
        let g = c.lookup(View::Global(Scope::Group(0)), "max_size").unwrap();
        assert!(g.explicit && g.value == ParamValue::ByteSize(Some(5)));
        let ga = c.lookup(View::Global(Scope::All), "max_size").unwrap();
        assert!(!ga.explicit && ga.origin.tier == Tier::Default);
        let docs = c.lookup(View::Session(Scope::Group(1)), "max_size").unwrap();
        assert_eq!(docs.origin.tier, Tier::Default, "other groups unaffected");
        assert!(c.has_overrides(View::Session(Scope::Codec(1))));
        assert!(!c.has_overrides(View::Session(Scope::Codec(0))));
    }

    #[test]
    fn session_all_fans_out_and_resets() {
        let mut c = Cascade::new(index(), &GlobalDefaults::new());
        c.set(Target::Session(Scope::All), "metadata", ParamValue::Enum(1)).unwrap();
        let l = c.lookup(View::Session(Scope::All), "metadata").unwrap();
        assert!(l.explicit && l.value == ParamValue::Enum(1));
        assert!(c.lookup(View::Session(Scope::Group(1)), "metadata").unwrap().explicit);
        c.set(Target::Session(Scope::Group(1)), "metadata", ParamValue::Enum(0)).unwrap();
        assert!(!c.lookup(View::Session(Scope::All), "metadata").unwrap().explicit, "groups disagree");
        assert!(c.reset(Target::Session(Scope::All)));
        assert_eq!(c.resolve(F, 1, None).value(&METADATA), METADATA.default_value());
    }

    #[test]
    fn validation_and_unknown_keys() {
        let mut c = Cascade::new(index(), &GlobalDefaults::new());
        assert!(matches!(c.set(FT, "nope", ParamValue::Bool(true)), Err(CascadeError::UnknownKey { .. })));
        assert!(matches!(c.set(FT, "intensity", ParamValue::Bool(true)), Err(CascadeError::Invalid(_))));
        assert!(matches!(
            c.set(Target::Session(Scope::Codec(9)), "intensity", ParamValue::Enum(0)),
            Err(CascadeError::UnknownScope(_))
        ));
        assert_eq!(c.set(FT, "level", ParamValue::Number(99.0)).unwrap(), ParamValue::Number(6.0));
        assert!(
            c.set(Target::Session(Scope::Group(1)), "level", ParamValue::Number(1.0)).is_err(),
            "docs has no level"
        );
        assert_eq!(c.set_text(FT, "max-size", "1MB").unwrap(), ParamValue::ByteSize(Some(1_000_000)));
        assert!(c.reset_key(FT, "max_size"));
        assert!(!c.reset_key(FT, "max_size"));
        assert!(c.has_file_overrides(F));
        assert!(c.reset_key(FT, "level"));
        assert!(!c.has_file_overrides(F), "empty override sets are dropped");
        assert_eq!(c.resolve(F, 0, Some(0)).byte_size(&MAX_SIZE), None);
    }

    #[test]
    fn memo_is_shared_and_invalidated() {
        let mut c = Cascade::new(index(), &GlobalDefaults::new());
        let a = c.resolve(FileId(1), 0, Some(0));
        let b = c.resolve(FileId(2), 0, Some(0));
        assert!(Arc::ptr_eq(&a, &b), "files without overrides share one config");
        c.set(Target::Session(Scope::Group(0)), "intensity", ParamValue::Enum(2)).unwrap();
        let d = c.resolve(FileId(2), 0, Some(0));
        assert!(!Arc::ptr_eq(&a, &d));
        assert_eq!(d.value(&INTENSITY), ParamValue::Enum(2));
        c.set(Target::File { file: FileId(3), group: 0, codec: Some(0) }, "intensity", ParamValue::Enum(0)).unwrap();
        let e = c.resolve(FileId(3), 0, Some(0));
        assert_eq!(e.value(&INTENSITY), ParamValue::Enum(0));
        assert!(Arc::ptr_eq(&d, &c.resolve(FileId(4), 0, Some(0))), "a file override leaves the shared config");
        c.forget_file(FileId(3));
        assert_eq!(c.resolve(FileId(3), 0, Some(0)).value(&INTENSITY), ParamValue::Enum(2));
        let all = c.lookup_all(View::Session(Scope::Codec(0)));
        assert_eq!(all.len(), common::COMMON.len() + 1);
        assert_eq!(all[0].def.key, "intensity");
    }
}
