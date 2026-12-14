//! The configuration compartment's rows: UI scopes to cascade views and targets, lookups to
//! [`Setting`]s, and the `[shell]` and `[performance]` tables as parameters.

use lighter_core::cascade::{self, Lookup, Target, Tier, View};
use lighter_core::config::{
    OutputSettings, PerformanceSettings, ShellAction, ShellMode, ShellSettings, display_name_pattern,
};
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

pub(crate) const AUTO_START: ParamDef = ParamDef::new("auto_start", "AUTO START", ParamKind::Bool { default: true })
    .with_help("Starts compressing files automatically as soon as you drop or add them.");
pub(crate) const FILE_NAME: ParamDef =
    ParamDef::new("suffix", "FILE NAME", ParamKind::ByteSize { default: None }).with_help(
        "Pattern for saved copies beside originals. Use {name} for the original name and {date} for today's date (for example {name}.lighter or small_{name}).",
    );
pub(crate) const FOLDER: ParamDef = ParamDef::new("folder", "FOLDER", ParamKind::ByteSize { default: None }).with_help(
    "Optional folder where copies are saved instead of beside each original. Clear to save beside originals.",
);
pub(crate) const FILE_DATES: ParamDef = ParamDef::new(
    "preserve_timestamps",
    "FILE DATES",
    ParamKind::Enum { options: &["New", "Original"], default_idx: 0 },
)
.with_help("Uses the current time on new outputs, or keeps the original file's modified and created dates.");

/// A UI scope resolved against the session: where values are read and written.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Resolved {
    Global(cascade::Scope),
    Session(cascade::Scope),
    File { file: FileId, group: u8, codec: Option<u16> },
    Output,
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
            Scope::Output => Resolved::Output,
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
            Scope::Selection { .. } => return None,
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
            Resolved::Output | Resolved::Shell | Resolved::Performance => None,
        }
    }

    /// The parameter `key` of this scope.
    pub fn def(self, engine: &Engine, key: &str) -> Option<ParamDef> {
        match self {
            Resolved::Output => output_defs().into_iter().find(|d| d.key == key),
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
        Resolved::Output => output_rows(engine.output_settings()),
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
    Setting {
        def: l.def,
        value: l.value,
        origin: origin(l.origin.tier),
        explicit: l.explicit,
        mixed: false,
        display_override: None,
    }
}

fn inherited(l: Lookup) -> Setting {
    Setting { explicit: false, ..setting(l) }
}

/// A `[shell]`, `[output]` or `[performance]` row: explicit when it differs from the built-in default
/// (the Global tier holds it then).
fn table_row(def: ParamDef, value: ParamValue) -> Setting {
    let explicit = value != def.default_value();
    Setting {
        def,
        value,
        origin: if explicit { Origin::Global } else { Origin::Default },
        explicit,
        mixed: false,
        display_override: None,
    }
}

pub(crate) fn output_defs() -> [ParamDef; 4] {
    [AUTO_START, FILE_NAME, FOLDER, FILE_DATES]
}

fn output_rows(o: OutputSettings) -> Vec<Setting> {
    let default = OutputSettings::default();
    let suffix_explicit = o.suffix != default.suffix;
    let folder_explicit = !o.folder.is_empty();
    let folder_display = if o.folder.is_empty() { "Beside original".to_owned() } else { o.folder };
    vec![
        table_row(AUTO_START, ParamValue::Bool(o.auto_start)),
        Setting {
            def: FILE_NAME,
            value: ParamValue::ByteSize(None),
            origin: if suffix_explicit { Origin::Global } else { Origin::Default },
            explicit: suffix_explicit,
            mixed: false,
            display_override: Some(display_name_pattern(&o.suffix)),
        },
        Setting {
            def: FOLDER,
            value: ParamValue::ByteSize(None),
            origin: if folder_explicit { Origin::Global } else { Origin::Default },
            explicit: folder_explicit,
            mixed: false,
            display_override: Some(folder_display),
        },
        table_row(FILE_DATES, ParamValue::Enum(u16::from(o.preserve_timestamps))),
    ]
}

pub(crate) fn with_output(mut o: OutputSettings, key: &str, value: ParamValue) -> Option<OutputSettings> {
    match (key, value) {
        (k, ParamValue::Bool(b)) if k == AUTO_START.key => o.auto_start = b,
        (k, ParamValue::Enum(i)) if k == FILE_DATES.key => o.preserve_timestamps = i == 1,
        _ => return None,
    }
    Some(o)
}

fn shell_rows(s: ShellSettings, context_menu: Option<bool>) -> Vec<Setting> {
    let mode = match s.mode {
        ShellMode::App => 0,
        ShellMode::Background => 1,
    };
    let mut rows = Vec::with_capacity(7);
    if let Some(installed) = context_menu {
        rows.push(Setting {
            def: CONTEXT_MENU,
            value: ParamValue::Bool(installed),
            origin: Origin::Default,
            explicit: false,
            mixed: false,
            display_override: None,
        });
    }
    rows.push(table_row(shell::MODE, ParamValue::Enum(mode)));
    rows.push(table_row(shell::SUBMENU, ParamValue::Bool(s.submenu)));
    rows.push(table_row(shell::VIDEO_ACTION, ParamValue::Enum(s.video_action.enum_index_for(&shell::VIDEO_ACTIONS))));
    rows.push(table_row(shell::IMAGE_ACTION, ParamValue::Enum(s.image_action.enum_index_for(&shell::IMAGE_ACTIONS))));
    rows.push(table_row(shell::DOC_ACTION, ParamValue::Enum(s.doc_action.enum_index_for(&shell::DOC_ACTIONS))));
    rows.push(table_row(shell::AUDIO_ACTION, ParamValue::Enum(s.audio_action.enum_index_for(&shell::AUDIO_ACTIONS))));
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
            s.mode = if i == 1 { ShellMode::Background } else { ShellMode::App };
        }
        (k, ParamValue::Bool(b)) if k == shell::SUBMENU.key => s.submenu = b,
        (k, ParamValue::Enum(i)) if k == shell::VIDEO_ACTION.key => {
            s.video_action = ShellAction::from_enum_index(&shell::VIDEO_ACTIONS, i);
        }
        (k, ParamValue::Enum(i)) if k == shell::IMAGE_ACTION.key => {
            s.image_action = ShellAction::from_enum_index(&shell::IMAGE_ACTIONS, i);
        }
        (k, ParamValue::Enum(i)) if k == shell::DOC_ACTION.key => {
            s.doc_action = ShellAction::from_enum_index(&shell::DOC_ACTIONS, i);
        }
        (k, ParamValue::Enum(i)) if k == shell::AUDIO_ACTION.key => {
            s.audio_action = ShellAction::from_enum_index(&shell::AUDIO_ACTIONS, i);
        }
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
        let s = ShellSettings {
            mode: ShellMode::Background,
            submenu: true,
            video_action: ShellAction::Gif,
            image_action: ShellAction::Webp,
            doc_action: ShellAction::PdfPng,
            audio_action: ShellAction::Mp3,
        };
        let rows = shell_rows(s, None);
        assert_eq!(rows.len(), 6);
        assert!(rows.iter().all(|r| r.explicit));
        let back = rows.iter().try_fold(ShellSettings::default(), |acc, r| with_shell(acc, r.def.key, r.value));
        assert_eq!(back, Some(s));
        assert!(shell_rows(ShellSettings::default(), None).iter().all(|r| !r.explicit && r.origin == Origin::Default));

        let with_menu = shell_rows(s, Some(true));
        assert_eq!(with_menu.len(), 7);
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

        let o = OutputSettings::default();
        let o_rows = output_rows(o.clone());
        assert_eq!(o_rows.len(), 4);
        assert_eq!(o_rows[1].display_override.as_deref(), Some("{name}.lighter"));
        assert_eq!(o_rows[2].display_override.as_deref(), Some("Beside original"));
        let updated = with_output(
            with_output(o, AUTO_START.key, ParamValue::Bool(false)).unwrap(),
            FILE_DATES.key,
            ParamValue::Enum(1),
        )
        .unwrap();
        assert!(!updated.auto_start && updated.preserve_timestamps);
    }
}
