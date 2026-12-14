//! The configuration compartment's rows: UI scopes to cascade views and targets, lookups to
//! [`Setting`]s, and the `[shell]` and `[performance]` tables as parameters.

use lighter_core::cascade::{self, Lookup, Target, Tier, View};
use lighter_core::config::{PerformanceSettings, ShellMode, ShellSettings};
use lighter_core::files::FileId;
use lighter_core::session::{Engine, Session};
use lighter_plugin_sdk::common::shell;
use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue};

use super::catalog::Catalog;
use crate::backend::{Origin, Scope, Setting};

/// `[performance] eco_on_battery`.
const ECO: ParamDef = ParamDef::new("eco_on_battery", "ECO ON BATTERY", ParamKind::Bool { default: true }).with_help(
    "Uses half as many compression workers on battery power. This can extend battery life and slow down large batches.",
);
/// `[performance] hw_video_sessions`.
const VIDEO: ParamDef = ParamDef::new(
    "hw_video_sessions",
    "VIDEO ENCODERS",
    ParamKind::Number { min: 1.0, max: 4.0, step: 1.0, default: 2.0, unit: "" },
)
.with_help(
    "Limits how many videos use the graphics processor at once. Lower this if other apps slow down during encoding.",
);
const WORKERS_KEY: &str = "workers";
const WORKERS_HELP: &str = "Limits simultaneous compression jobs. Zero lets Lighter choose automatically, leaving one CPU core for the interface.";
/// Live OS context-menu state; managed through `lighter shell`, never persisted in `config.toml`.
pub(crate) const CONTEXT_MENU: ParamDef =
    ParamDef::new("context_menu", "CONTEXT MENU", ParamKind::Bool { default: false })
        .with_help("Adds or removes Make Lighter in your file manager's right-click menu.");

/// A UI scope resolved against the session: where values are read and written.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Resolved {
    Global(cascade::Scope),
    Session(cascade::Scope),
    File { file: FileId, group: u8, codec: Option<u16> },
    Shell,
    Performance,
}

impl Resolved {
    /// `ui_file` maps a UI file index to the core file, `file` reads its group and codec.
    pub fn new(
        scope: &Scope,
        catalog: &Catalog,
        file: impl FnOnce(u32) -> Option<(FileId, u8, Option<u16>)>,
    ) -> Option<Resolved> {
        Some(match scope {
            Scope::Global { group: None } => Resolved::Global(cascade::Scope::All),
            Scope::Global { group: Some(g) } => {
                (usize::from(*g) < catalog.groups.len()).then_some(Resolved::Global(cascade::Scope::Group(*g)))?
            }
            Scope::Shell => Resolved::Shell,
            Scope::Performance => Resolved::Performance,
            Scope::SessionAll => Resolved::Session(cascade::Scope::All),
            Scope::SessionGroup(g) => {
                (usize::from(*g) < catalog.groups.len()).then_some(Resolved::Session(cascade::Scope::Group(*g)))?
            }
            Scope::SessionCodec(id) => Resolved::Session(cascade::Scope::Codec(catalog.codec_index(id)?)),
            Scope::File(i) => {
                let (file, group, codec) = file(*i)?;
                Resolved::File { file, group, codec }
            }
        })
    }

    pub fn target(self) -> Option<Target> {
        match self {
            Resolved::Session(s) => Some(Target::Session(s)),
            Resolved::File { file, group, codec } => Some(Target::File { file, group, codec }),
            _ => None,
        }
    }

    /// The cascade scope whose definitions the rows show.
    fn defs_scope(self) -> Option<cascade::Scope> {
        match self {
            Resolved::Global(s) | Resolved::Session(s) => Some(s),
            Resolved::File { group, codec, .. } => {
                Some(codec.map_or(cascade::Scope::Group(group), cascade::Scope::Codec))
            }
            Resolved::Shell | Resolved::Performance => None,
        }
    }

    /// The parameter `key` of this scope.
    pub fn def(self, engine: &Engine, key: &str) -> Option<ParamDef> {
        match self {
            Resolved::Shell => (key == CONTEXT_MENU.key)
                .then_some(CONTEXT_MENU)
                .or_else(|| shell::SHELL.iter().find(|d| d.key == key).copied()),
            Resolved::Performance => performance_defs().into_iter().find(|d| d.key == key),
            _ => engine.params().def(self.defs_scope()?, key).copied(),
        }
    }

    pub fn session_view(self) -> Option<View> {
        match self.target()? {
            Target::Session(s) => Some(View::Session(s)),
            Target::File { file, group, codec } => Some(View::File { file, group, codec }),
        }
    }
}

/// Every row of a scope. Session scopes without a session inherit the Global Defaults.
pub(crate) fn rows(
    engine: &Engine,
    session: Option<&Session>,
    at: Resolved,
    context_menu: Option<bool>,
) -> Vec<Setting> {
    match at {
        Resolved::Global(s) => engine.global_lookup_all(s).into_iter().map(setting).collect(),
        Resolved::Session(s) => match session {
            Some(session) => session.lookup_all(View::Session(s)).into_iter().map(setting).collect(),
            None => engine.global_lookup_all(s).into_iter().map(inherited).collect(),
        },
        Resolved::File { file, group, codec } => match session {
            Some(session) => session.lookup_all(View::File { file, group, codec }).into_iter().map(setting).collect(),
            None => Vec::new(),
        },
        Resolved::Shell => shell_rows(engine.shell_settings(), context_menu),
        Resolved::Performance => performance_rows(engine.performance()),
    }
}

/// True when the scope itself sets a value.
pub(crate) fn has_overrides(engine: &Engine, session: Option<&Session>, catalog: &Catalog, at: Resolved) -> bool {
    match at {
        // Ctrl+A resets every session override, so any group or codec counts.
        Resolved::Session(cascade::Scope::All) => session.is_some_and(|s| {
            let explicit = |scope| s.lookup_all(View::Session(scope)).iter().any(|l| l.explicit);
            (0..catalog.groups.len()).any(|g| explicit(cascade::Scope::Group(g as u8)))
                || (0..catalog.codecs.len()).any(|c| explicit(cascade::Scope::Codec(c as u16)))
        }),
        _ => rows(engine, session, at, None).iter().any(|r| r.explicit),
    }
}

fn origin(tier: Tier) -> Origin {
    match tier {
        Tier::File => Origin::File,
        Tier::Session => Origin::Session,
        Tier::Global => Origin::Global,
        Tier::Default => Origin::Default,
    }
}

pub(super) fn setting(l: Lookup) -> Setting {
    Setting { def: l.def, value: l.value, origin: origin(l.origin.tier), explicit: l.explicit }
}

fn inherited(l: Lookup) -> Setting {
    Setting { explicit: false, ..setting(l) }
}

/// A `[shell]` or `[performance]` row: explicit when it differs from the built-in default
/// (the Global tier holds it then).
fn table_row(def: ParamDef, value: ParamValue) -> Setting {
    let explicit = value != def.default_value();
    Setting { def, value, origin: if explicit { Origin::Global } else { Origin::Default }, explicit }
}

fn shell_rows(s: ShellSettings, context_menu: Option<bool>) -> Vec<Setting> {
    let mode = match s.mode {
        ShellMode::Instant => 0,
        ShellMode::Slab => 1,
    };
    let mut rows = Vec::with_capacity(3);
    if let Some(installed) = context_menu {
        rows.push(Setting {
            def: CONTEXT_MENU,
            value: ParamValue::Bool(installed),
            origin: Origin::Default,
            explicit: false,
        });
    }
    rows.push(table_row(shell::MODE, ParamValue::Enum(mode)));
    rows.push(table_row(shell::SUBMENU, ParamValue::Bool(s.submenu)));
    rows
}

/// `WORKERS` runs from 0 (one per core, minus one) to one per core.
fn workers_def() -> ParamDef {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    ParamDef::new(
        WORKERS_KEY,
        "WORKERS",
        ParamKind::Number { min: 0.0, max: cores as f64, step: 1.0, default: 0.0, unit: "" },
    )
    .with_help(WORKERS_HELP)
}

fn performance_defs() -> [ParamDef; 3] {
    [ECO, VIDEO, workers_def()]
}

fn performance_rows(p: PerformanceSettings) -> Vec<Setting> {
    let [eco, video, workers] = performance_defs();
    vec![
        table_row(eco, ParamValue::Bool(p.eco_on_battery)),
        table_row(video, ParamValue::Number(f64::from(p.hw_video_sessions))),
        table_row(workers, ParamValue::Number(p.workers.unwrap_or(0) as f64)),
    ]
}

/// `[shell]` with `key` set to `value` (already validated against its definition).
pub(crate) fn with_shell(mut s: ShellSettings, key: &str, value: ParamValue) -> Option<ShellSettings> {
    match (key, value) {
        (k, ParamValue::Enum(i)) if k == shell::MODE.key => {
            s.mode = if i == 1 { ShellMode::Slab } else { ShellMode::Instant };
        }
        (k, ParamValue::Bool(b)) if k == shell::SUBMENU.key => s.submenu = b,
        _ => return None,
    }
    Some(s)
}

/// `[performance]` with `key` set to `value` (already validated against its definition).
pub(crate) fn with_performance(
    mut p: PerformanceSettings,
    key: &str,
    value: ParamValue,
) -> Option<PerformanceSettings> {
    match (key, value) {
        ("eco_on_battery", ParamValue::Bool(b)) => p.eco_on_battery = b,
        ("hw_video_sessions", ParamValue::Number(n)) => p.hw_video_sessions = n.round().clamp(1.0, 4.0) as u8,
        (WORKERS_KEY, ParamValue::Number(n)) => p.workers = (n >= 1.0).then_some(n.round() as usize),
        _ => return None,
    }
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_and_performance_rows_round_trip() {
        let s = ShellSettings { mode: ShellMode::Slab, submenu: true };
        let rows = shell_rows(s, None);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.explicit));
        let back = rows.iter().try_fold(ShellSettings::default(), |acc, r| with_shell(acc, r.def.key, r.value));
        assert_eq!(back, Some(s));
        assert!(shell_rows(ShellSettings::default(), None).iter().all(|r| !r.explicit && r.origin == Origin::Default));

        let with_menu = shell_rows(s, Some(true));
        assert_eq!(with_menu.len(), 3);
        assert_eq!(with_menu[0].def.key, CONTEXT_MENU.key);
        assert_eq!(with_menu[0].value, ParamValue::Bool(true));
        assert!(!with_menu[0].explicit);
        assert_eq!(shell_rows(s, Some(false))[0].value, ParamValue::Bool(false));

        let p = PerformanceSettings { eco_on_battery: false, hw_video_sessions: 3, workers: Some(1) };
        let rows = performance_rows(p);
        let back =
            rows.iter().try_fold(PerformanceSettings::default(), |acc, r| with_performance(acc, r.def.key, r.value));
        assert_eq!(back, Some(p));
        let auto = with_performance(p, WORKERS_KEY, ParamValue::Number(0.0)).unwrap();
        assert_eq!(auto.workers, None);
        assert_eq!(with_shell(s, "mode", ParamValue::Bool(true)), None, "wrong kind");
    }
}
