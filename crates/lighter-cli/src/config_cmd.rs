//! `lighter config get|set|reset|path`: Global Defaults in `config.toml`, validated against the
//! same schema as the flags.
//!
//! Keys are written the way flags are: `intensity`, `images.format`, `png.level` (or
//! `codec.png.level`), plus `shell.*`, `output.*` and `performance.*`.

use clap::ArgMatches;
use lighter_core::cascade::{Scope, Tier};
use lighter_core::config::{
    ConfigScope, OutputSettings, PerformanceSettings, ShellAction, ShellMode, ShellSettings, find_def,
    normalize_name_pattern,
};
use lighter_core::session::Engine;
use lighter_plugin_sdk::common::shell;
use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue, bytesize};
use lighter_registry::{Registry, SchemaDoc};

use crate::Exit;
use crate::console::{Stream, Style, stdout_is_terminal};
use crate::engine::Loaded;

const SHELL_KEYS: &str = "mode, submenu, video-action, image-action, doc-action, audio-action";
const OUTPUT_KEYS: &str = "auto-start, name, suffix, folder, preserve-timestamps";
const PERFORMANCE_KEYS: &str = "eco-on-battery, hw-video-sessions, workers";

/// A setting named on the command line.
#[derive(Debug, Clone, PartialEq)]
enum Key {
    Param { scope: Scope, config_scope: ConfigScope, def: ParamDef },
    ShellMode,
    ShellSubmenu,
    ShellVideoAction,
    ShellImageAction,
    ShellDocAction,
    ShellAudioAction,
    OutputAutoStart,
    OutputSuffix,
    OutputFolder,
    OutputPreserveTimestamps,
    EcoOnBattery,
    HwVideoSessions,
    Workers,
}

fn parse_key(text: &str, schema: &SchemaDoc, registry: &Registry) -> Result<Key, String> {
    let text = text.trim().to_ascii_lowercase();
    let normalized = text.replace('-', "_");
    match normalized.as_str() {
        "shell.mode" => return Ok(Key::ShellMode),
        "shell.submenu" => return Ok(Key::ShellSubmenu),
        "shell.video_action" => return Ok(Key::ShellVideoAction),
        "shell.image_action" => return Ok(Key::ShellImageAction),
        "shell.doc_action" => return Ok(Key::ShellDocAction),
        "shell.audio_action" => return Ok(Key::ShellAudioAction),
        "output.auto_start" => return Ok(Key::OutputAutoStart),
        "output.name" | "output.suffix" => return Ok(Key::OutputSuffix),
        "output.folder" => return Ok(Key::OutputFolder),
        "output.preserve_timestamps" => return Ok(Key::OutputPreserveTimestamps),
        "performance.eco_on_battery" => return Ok(Key::EcoOnBattery),
        "performance.hw_video_sessions" => return Ok(Key::HwVideoSessions),
        "performance.workers" => return Ok(Key::Workers),
        s if s.starts_with("shell.") => return Err(format!("unknown setting {text}; shell has {SHELL_KEYS}")),
        s if s.starts_with("output.") => return Err(format!("unknown setting {text}; output has {OUTPUT_KEYS}")),
        s if s.starts_with("performance.") => {
            return Err(format!("unknown setting {text}; performance has {PERFORMANCE_KEYS}"));
        }
        _ => {}
    }
    let (config_scope, key) = match text.rsplit_once('.') {
        Some((scope, key)) => {
            let cs = ConfigScope::parse(scope, schema)
                .ok_or_else(|| format!("{text}: there is no group or codec {scope}; `lighter --help` lists them"))?;
            (cs, key.to_owned())
        }
        None => (ConfigScope::All, text.clone()),
    };
    let def = find_def(schema, &config_scope, &key).ok_or_else(|| unknown_key(&key, &config_scope, schema))?;
    let scope = match &config_scope {
        ConfigScope::All => Scope::All,
        ConfigScope::Group(id) => Scope::Group(registry.group_by_id(id).map(|g| g.index).ok_or("unknown group")?),
        ConfigScope::Codec(id) => Scope::Codec(registry.codec_by_id(id).map(|c| c.index).ok_or("unknown codec")?),
    };
    Ok(Key::Param { scope, config_scope, def })
}

/// `format` alone is not a setting of every file type: say where it is.
fn unknown_key(key: &str, scope: &ConfigScope, schema: &SchemaDoc) -> String {
    let key = key.replace('-', "_");
    let mut owners: Vec<String> =
        schema.groups.iter().filter(|g| g.params.iter().any(|p| p.key == key)).map(|g| g.id.to_owned()).collect();
    owners.extend(schema.codecs.iter().filter(|c| c.params.iter().any(|p| p.key == key)).map(|c| c.id.to_owned()));
    let shown = key.replace('_', "-");
    let owner = match scope {
        ConfigScope::All => String::new(),
        ConfigScope::Group(id) | ConfigScope::Codec(id) => format!("{id}."),
    };
    match owners.as_slice() {
        [] => format!("there is no setting {owner}{shown}; `lighter --help` lists every setting"),
        [only] if !owner.is_empty() && format!("{only}.") != owner => {
            format!("there is no setting {owner}{shown}; did you mean {only}.{shown}?")
        }
        _ if !owner.is_empty() => format!("there is no setting {owner}{shown}; `lighter --help` lists every setting"),
        _ => {
            let examples: Vec<String> = owners.iter().take(4).map(|o| format!("{o}.{shown}")).collect();
            format!("{shown} is set per file type: {}", examples.join(", "))
        }
    }
}

/// The key as people type it back: `intensity`, `images.format`, `png.level`.
fn key_name(config_scope: &ConfigScope, def: &ParamDef) -> String {
    match config_scope {
        ConfigScope::All => def.flag_key(),
        ConfigScope::Group(g) => format!("{g}.{}", def.flag_key()),
        ConfigScope::Codec(c) => format!("{c}.{}", def.flag_key()),
    }
}

/// A value the way `config set` accepts it back.
fn value_text(def: &ParamDef, value: ParamValue) -> String {
    match (def.kind, value) {
        (ParamKind::Enum { .. }, ParamValue::Enum(i)) => {
            def.option_slugs().get(i as usize).cloned().unwrap_or_else(|| def.display(value))
        }
        (ParamKind::Bool { .. }, ParamValue::Bool(b)) => on_off(b).to_owned(),
        (ParamKind::ByteSize { .. }, ParamValue::ByteSize(Some(b))) => bytesize::format_si_compact(b).replace(' ', ""),
        (ParamKind::ByteSize { .. }, ParamValue::ByteSize(None)) => "off".to_owned(),
        (ParamKind::Number { .. }, ParamValue::Number(n)) => format!("{n}"),
        _ => def.display(value),
    }
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn scope_label(scope: Scope, engine: &Engine) -> String {
    let registry = engine.registry();
    match scope {
        Scope::All => "all".to_owned(),
        Scope::Group(g) => registry.group(g).map_or_else(|| format!("group {g}"), |g| g.id.to_owned()),
        Scope::Codec(c) => registry.codec(c).map_or_else(|| format!("codec {c}"), |c| c.plugin.id().to_owned()),
    }
}

fn workers_text(w: Option<usize>) -> String {
    w.map_or_else(|| "auto".to_owned(), |n| n.to_string())
}

pub fn run(loaded: Loaded, matches: &ArgMatches) -> Exit {
    if let Some(("path", _)) = matches.subcommand() {
        println!("{}", lighter_core::paths::display_path(&loaded.paths.config_file()).display());
        return Exit::Ok;
    }
    let schema = loaded.schema.clone();
    let started = match loaded.start() {
        Ok(s) => s,
        Err(e) => return crate::fail(format!("{e:#}")),
    };
    started.warn(false);
    let engine = started.engine.clone();
    let style = Style::for_stream(stdout_is_terminal(), Stream::Stdout);
    let key_arg = |m: &ArgMatches| m.get_one::<String>("key").cloned();
    let result = match matches.subcommand() {
        Some(("get", m)) => match key_arg(m) {
            Some(k) => get(&engine, &schema, &k, &style),
            None => list(&engine, &schema, &style),
        },
        Some(("set", m)) => {
            let key = key_arg(m).unwrap_or_default();
            let value = m.get_one::<String>("value").cloned().unwrap_or_default();
            set(&engine, &schema, &key, &value)
        }
        Some(("reset", m)) => {
            if m.get_flag("all") {
                reset_all(&engine)
            } else {
                reset(&engine, &schema, &key_arg(m).unwrap_or_default(), &style)
            }
        }
        _ => Err("unknown config command".to_owned()),
    };
    engine.shutdown();
    match result {
        Ok(()) => Exit::Ok,
        Err(e) => crate::fail(e),
    }
}

fn get(engine: &Engine, schema: &SchemaDoc, key: &str, style: &Style) -> Result<(), String> {
    let line = match parse_key(key, schema, engine.registry())? {
        Key::Param { scope, config_scope, def } => {
            let lookup =
                engine.global_lookup(scope, def.key).ok_or_else(|| format!("{key} is not a setting of {scope:?}"))?;
            let origin = match (lookup.origin.tier, lookup.origin.scope) {
                (Tier::Default, _) => "default".to_owned(),
                (_, Some(s)) if s == scope => "set".to_owned(),
                (_, Some(s)) => format!("from {}", scope_label(s, engine)),
                (_, None) => "set".to_owned(),
            };
            format!(
                "{} = {}  {}",
                key_name(&config_scope, &def),
                value_text(&def, lookup.value),
                style.muted(&format!("({origin})"))
            )
        }
        Key::ShellMode => format!("shell.mode = {}", engine.shell_settings().mode.as_str()),
        Key::ShellSubmenu => format!("shell.submenu = {}", on_off(engine.shell_settings().submenu)),
        Key::ShellVideoAction => format!("shell.video-action = {}", engine.shell_settings().video_action.as_str()),
        Key::ShellImageAction => format!("shell.image-action = {}", engine.shell_settings().image_action.as_str()),
        Key::ShellDocAction => format!("shell.doc-action = {}", engine.shell_settings().doc_action.as_str()),
        Key::ShellAudioAction => format!("shell.audio-action = {}", engine.shell_settings().audio_action.as_str()),
        Key::OutputAutoStart => format!("output.auto-start = {}", on_off(engine.output_settings().auto_start)),
        Key::OutputSuffix => format!("output.suffix = {:?}", engine.output_settings().suffix),
        Key::OutputFolder => format!("output.folder = {:?}", engine.output_settings().folder),
        Key::OutputPreserveTimestamps => {
            format!("output.preserve-timestamps = {}", on_off(engine.output_settings().preserve_timestamps))
        }
        Key::EcoOnBattery => format!("performance.eco-on-battery = {}", on_off(engine.performance().eco_on_battery)),
        Key::HwVideoSessions => format!("performance.hw-video-sessions = {}", engine.performance().hw_video_sessions),
        Key::Workers => format!("performance.workers = {}", workers_text(engine.performance().workers)),
    };
    println!("{line}");
    Ok(())
}

/// Every value that differs from the built-in defaults.
fn list(engine: &Engine, schema: &SchemaDoc, style: &Style) -> Result<(), String> {
    let mut lines = Vec::new();
    let global = engine.global();
    for (scope, values) in global.scopes() {
        for (key, value) in values {
            if let Some(def) = find_def(schema, scope, key) {
                lines.push(format!("{} = {}", key_name(scope, &def), value_text(&def, *value)));
            }
        }
    }
    let shell_now = engine.shell_settings();
    let shell_default = ShellSettings::default();
    if shell_now.mode != shell_default.mode {
        lines.push(format!("shell.mode = {}", shell_now.mode.as_str()));
    }
    if shell_now.submenu != shell_default.submenu {
        lines.push(format!("shell.submenu = {}", on_off(shell_now.submenu)));
    }
    if shell_now.video_action != shell_default.video_action {
        lines.push(format!("shell.video-action = {}", shell_now.video_action.as_str()));
    }
    if shell_now.image_action != shell_default.image_action {
        lines.push(format!("shell.image-action = {}", shell_now.image_action.as_str()));
    }
    if shell_now.doc_action != shell_default.doc_action {
        lines.push(format!("shell.doc-action = {}", shell_now.doc_action.as_str()));
    }
    if shell_now.audio_action != shell_default.audio_action {
        lines.push(format!("shell.audio-action = {}", shell_now.audio_action.as_str()));
    }
    let out = engine.output_settings();
    let out_default = OutputSettings::default();
    if out.auto_start != out_default.auto_start {
        lines.push(format!("output.auto-start = {}", on_off(out.auto_start)));
    }
    if out.suffix != out_default.suffix {
        lines.push(format!("output.suffix = {:?}", out.suffix));
    }
    if out.folder != out_default.folder {
        lines.push(format!("output.folder = {:?}", out.folder));
    }
    if out.preserve_timestamps != out_default.preserve_timestamps {
        lines.push(format!("output.preserve-timestamps = {}", on_off(out.preserve_timestamps)));
    }
    let perf = engine.performance();
    let perf_default = PerformanceSettings::default();
    if perf.eco_on_battery != perf_default.eco_on_battery {
        lines.push(format!("performance.eco-on-battery = {}", on_off(perf.eco_on_battery)));
    }
    if perf.hw_video_sessions != perf_default.hw_video_sessions {
        lines.push(format!("performance.hw-video-sessions = {}", perf.hw_video_sessions));
    }
    if perf.workers != perf_default.workers {
        lines.push(format!("performance.workers = {}", workers_text(perf.workers)));
    }
    if lines.is_empty() {
        println!(
            "{}",
            style.muted("Every setting is at its default. Change one with `lighter config set <key> <value>`.")
        );
    } else {
        for line in lines {
            println!("{line}");
        }
    }
    Ok(())
}

fn parse_shell_action(opts: &[ShellAction], value: &str) -> Result<ShellAction, String> {
    ShellAction::parse_for(opts, value).ok_or_else(|| {
        let valid = opts.iter().map(|a| a.as_str()).collect::<Vec<_>>().join(", ");
        format!("expected one of: {valid}, not {value:?}")
    })
}

fn parse_bool(def: &ParamDef, value: &str) -> Result<bool, String> {
    match def.parse(value) {
        Ok(ParamValue::Bool(b)) => Ok(b),
        _ => Err(format!("expected on or off, not {value:?}")),
    }
}

fn set(engine: &Engine, schema: &SchemaDoc, key: &str, value: &str) -> Result<(), String> {
    let key = parse_key(key, schema, engine.registry())?;
    let line = match key {
        Key::Param { scope, config_scope, def } => {
            let v = engine.set_global_text(scope, def.key, value).map_err(|e| e.to_string())?;
            format!("{} = {}", key_name(&config_scope, &def), value_text(&def, v))
        }
        Key::ShellMode => {
            let mode = ShellMode::parse(value)
                .ok_or_else(|| format!("expected one of: {}, not {value:?}", shell::MODE.option_slugs().join(", ")))?;
            engine.set_shell_settings(ShellSettings { mode, ..engine.shell_settings() });
            format!("shell.mode = {}", mode.as_str())
        }
        Key::ShellSubmenu => {
            let submenu = parse_bool(&shell::SUBMENU, value)?;
            engine.set_shell_settings(ShellSettings { submenu, ..engine.shell_settings() });
            format!("shell.submenu = {}", on_off(submenu))
        }
        Key::ShellVideoAction => {
            let video_action = parse_shell_action(&shell::VIDEO_ACTIONS, value)?;
            engine.set_shell_settings(ShellSettings { video_action, ..engine.shell_settings() });
            format!("shell.video-action = {}", video_action.as_str())
        }
        Key::ShellImageAction => {
            let image_action = parse_shell_action(&shell::IMAGE_ACTIONS, value)?;
            engine.set_shell_settings(ShellSettings { image_action, ..engine.shell_settings() });
            format!("shell.image-action = {}", image_action.as_str())
        }
        Key::ShellDocAction => {
            let doc_action = parse_shell_action(&shell::DOC_ACTIONS, value)?;
            engine.set_shell_settings(ShellSettings { doc_action, ..engine.shell_settings() });
            format!("shell.doc-action = {}", doc_action.as_str())
        }
        Key::ShellAudioAction => {
            let audio_action = parse_shell_action(&shell::AUDIO_ACTIONS, value)?;
            engine.set_shell_settings(ShellSettings { audio_action, ..engine.shell_settings() });
            format!("shell.audio-action = {}", audio_action.as_str())
        }
        Key::OutputAutoStart => {
            let def = ParamDef::new("auto_start", "AUTO START", ParamKind::Bool { default: true });
            let auto_start = parse_bool(&def, value)?;
            engine
                .set_output_settings(OutputSettings { auto_start, ..engine.output_settings() })
                .map_err(|e| e.to_string())?;
            format!("output.auto-start = {}", on_off(auto_start))
        }
        Key::OutputSuffix => {
            let suffix = normalize_name_pattern(value)?;
            engine
                .set_output_settings(OutputSettings { suffix: suffix.clone(), ..engine.output_settings() })
                .map_err(|e| e.to_string())?;
            format!("output.suffix = {suffix:?}")
        }
        Key::OutputFolder => {
            let folder = value.trim().to_owned();
            engine
                .set_output_settings(OutputSettings { folder: folder.clone(), ..engine.output_settings() })
                .map_err(|e| e.to_string())?;
            format!("output.folder = {folder:?}")
        }
        Key::OutputPreserveTimestamps => {
            let preserve_timestamps = match value.trim().to_ascii_lowercase().as_str() {
                "original" => true,
                "new" => false,
                _ => {
                    let def = ParamDef::new("preserve_timestamps", "FILE DATES", ParamKind::Bool { default: false });
                    parse_bool(&def, value)?
                }
            };
            engine
                .set_output_settings(OutputSettings { preserve_timestamps, ..engine.output_settings() })
                .map_err(|e| e.to_string())?;
            format!("output.preserve-timestamps = {}", on_off(preserve_timestamps))
        }
        Key::EcoOnBattery => {
            let def = ParamDef::new("eco_on_battery", "ECO", ParamKind::Bool { default: true });
            let eco_on_battery = parse_bool(&def, value)?;
            engine.set_performance(PerformanceSettings { eco_on_battery, ..engine.performance() });
            format!("performance.eco-on-battery = {}", on_off(eco_on_battery))
        }
        Key::HwVideoSessions => {
            let n: u8 = value
                .trim()
                .parse()
                .ok()
                .filter(|n| (1..=4).contains(n))
                .ok_or_else(|| format!("expected a number from 1 to 4, not {value:?}"))?;
            engine.set_performance(PerformanceSettings { hw_video_sessions: n, ..engine.performance() });
            format!("performance.hw-video-sessions = {n}")
        }
        Key::Workers => {
            let workers = match value.trim().to_ascii_lowercase().as_str() {
                "auto" | "0" => None,
                n => Some(
                    n.parse::<usize>()
                        .ok()
                        .filter(|&n| (1..=1024).contains(&n))
                        .ok_or_else(|| format!("expected auto or a number of workers, not {value:?}"))?,
                ),
            };
            engine.set_performance(PerformanceSettings { workers, ..engine.performance() });
            format!("performance.workers = {}", workers_text(workers))
        }
    };
    engine.save_global().map_err(|e| e.to_string())?;
    println!("{line}");
    Ok(())
}

fn reset(engine: &Engine, schema: &SchemaDoc, key: &str, style: &Style) -> Result<(), String> {
    let parsed = parse_key(key, schema, engine.registry())?;
    match &parsed {
        Key::Param { scope, def, .. } => {
            engine.reset_global(*scope, Some(def.key));
        }
        Key::ShellMode => {
            engine.set_shell_settings(ShellSettings { mode: ShellMode::default(), ..engine.shell_settings() })
        }
        Key::ShellSubmenu => engine
            .set_shell_settings(ShellSettings { submenu: ShellSettings::default().submenu, ..engine.shell_settings() }),
        Key::ShellVideoAction => {
            engine.set_shell_settings(ShellSettings { video_action: ShellAction::default(), ..engine.shell_settings() })
        }
        Key::ShellImageAction => {
            engine.set_shell_settings(ShellSettings { image_action: ShellAction::default(), ..engine.shell_settings() })
        }
        Key::ShellDocAction => {
            engine.set_shell_settings(ShellSettings { doc_action: ShellAction::default(), ..engine.shell_settings() })
        }
        Key::ShellAudioAction => {
            engine.set_shell_settings(ShellSettings { audio_action: ShellAction::default(), ..engine.shell_settings() })
        }
        Key::OutputAutoStart => {
            engine
                .set_output_settings(OutputSettings {
                    auto_start: OutputSettings::default().auto_start,
                    ..engine.output_settings()
                })
                .map_err(|e| e.to_string())?;
        }
        Key::OutputSuffix => {
            engine
                .set_output_settings(OutputSettings {
                    suffix: OutputSettings::default().suffix,
                    ..engine.output_settings()
                })
                .map_err(|e| e.to_string())?;
        }
        Key::OutputFolder => {
            engine
                .set_output_settings(OutputSettings {
                    folder: OutputSettings::default().folder,
                    ..engine.output_settings()
                })
                .map_err(|e| e.to_string())?;
        }
        Key::OutputPreserveTimestamps => {
            engine
                .set_output_settings(OutputSettings {
                    preserve_timestamps: OutputSettings::default().preserve_timestamps,
                    ..engine.output_settings()
                })
                .map_err(|e| e.to_string())?;
        }
        Key::EcoOnBattery => engine.set_performance(PerformanceSettings {
            eco_on_battery: PerformanceSettings::default().eco_on_battery,
            ..engine.performance()
        }),
        Key::HwVideoSessions => engine.set_performance(PerformanceSettings {
            hw_video_sessions: PerformanceSettings::default().hw_video_sessions,
            ..engine.performance()
        }),
        Key::Workers => engine.set_performance(PerformanceSettings { workers: None, ..engine.performance() }),
    }
    engine.save_global().map_err(|e| e.to_string())?;
    get(engine, schema, key, style)
}

fn reset_all(engine: &Engine) -> Result<(), String> {
    engine.reset_global(Scope::All, None);
    for g in engine.registry().groups() {
        engine.reset_global(Scope::Group(g.index), None);
    }
    for c in engine.registry().codecs() {
        engine.reset_global(Scope::Codec(c.index), None);
    }
    engine.set_shell_settings(ShellSettings::default());
    engine.set_output_settings(OutputSettings::default()).map_err(|e| e.to_string())?;
    engine.set_performance(PerformanceSettings::default());
    engine.save_global().map_err(|e| e.to_string())?;
    println!("Every setting is back to its default");
    Ok(())
}
