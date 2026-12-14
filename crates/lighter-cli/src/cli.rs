//! The command line, built at runtime from the registry schema.
//!
//! Every parameter a group or codec declares becomes a flag: `--<group>.<param>` (the group's
//! own parameters plus the common ones, so `--images.max-size 500KB` works) and
//! `--<codec>.<param>`. The common parameters are also top-level flags (`--intensity`,
//! `--max-size`, `--output`, `--metadata`), `--overwrite` is short for `--output overwrite`,
//! and `--format` sets the output format of every group that offers it.

use std::ffi::OsStr;
use std::path::PathBuf;

use clap::builder::{PossibleValue, TypedValueParser};
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgGroup, Command, value_parser};
use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue, common};
use lighter_registry::SchemaDoc;

/// Where a generated flag writes its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlagScope {
    /// Common parameter for every group.
    All,
    Group(&'static str),
    Codec(&'static str),
}

/// One flag generated from a parameter definition.
#[derive(Debug, Clone)]
pub struct ParamFlag {
    /// Argument id and long name without the dashes (`max-size`, `images.format`, `png.level`).
    pub long: String,
    pub scope: FlagScope,
    pub def: ParamDef,
}

/// Every generated flag, in help order: common, then groups, then codecs.
pub fn param_flags(schema: &SchemaDoc) -> Vec<ParamFlag> {
    let mut flags: Vec<ParamFlag> =
        schema.common.iter().map(|def| ParamFlag { long: def.flag_key(), scope: FlagScope::All, def: *def }).collect();
    for group in &schema.groups {
        for def in schema.common.iter().chain(group.params.iter()) {
            let long = format!("{}.{}", group.id, def.flag_key());
            if flags.iter().all(|f| f.long != long) {
                flags.push(ParamFlag { long, scope: FlagScope::Group(group.id), def: *def });
            }
        }
    }
    for codec in &schema.codecs {
        for def in &codec.params {
            let long = format!("{}.{}", codec.id, def.flag_key());
            if flags.iter().all(|f| f.long != long) {
                flags.push(ParamFlag { long, scope: FlagScope::Codec(codec.id), def: *def });
            }
        }
    }
    flags
}

/// Every `format` option any group or codec offers (`--format` values), in schema order.
pub fn format_options(schema: &SchemaDoc) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let defs = schema.groups.iter().flat_map(|g| g.params.iter()).chain(schema.codecs.iter().flat_map(|c| &c.params));
    for def in defs.filter(|d| matches!(d.key, "format" | "video_format")) {
        for slug in def.option_slugs() {
            if !out.contains(&slug) {
                out.push(slug);
            }
        }
    }
    out
}

/// Spellings people type for formats whose option has another name.
pub fn canonical_format(text: &str) -> String {
    let lower = text.trim().trim_start_matches('.').to_ascii_lowercase();
    match lower.as_str() {
        "jpg" | "jpe" | "jfif" => "jpeg".to_owned(),
        "m4a" => "aac".to_owned(),
        "jpegxl" | "jpeg-xl" => "jxl".to_owned(),
        _ => lower.chars().filter(char::is_ascii_alphanumeric).collect(),
    }
}

/// Parses a flag value with its parameter definition (`2MB`, `aggressive`, `on`).
#[derive(Clone)]
struct ParamParser(ParamDef);

impl TypedValueParser for ParamParser {
    type Value = ParamValue;

    fn parse_ref(&self, cmd: &Command, arg: Option<&Arg>, value: &OsStr) -> Result<ParamValue, clap::Error> {
        let flag = arg.and_then(Arg::get_long).map(|l| format!("--{l}")).unwrap_or_else(|| self.0.flag_key());
        let Some(text) = value.to_str() else {
            return Err(clap::Error::raw(ErrorKind::InvalidUtf8, format!("the value of {flag} is not valid UTF-8\n"))
                .with_cmd(cmd));
        };
        self.0.parse(text).map_err(|e| {
            clap::Error::raw(
                ErrorKind::ValueValidation,
                format!("invalid value '{text}' for '{flag}': expected {}\n", e.expected),
            )
            .with_cmd(cmd)
        })
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        match self.0.kind {
            ParamKind::Enum { .. } => Some(Box::new(self.0.option_slugs().into_iter().map(PossibleValue::new))),
            ParamKind::Bool { .. } => Some(Box::new(["on", "off"].into_iter().map(PossibleValue::new))),
            _ => None,
        }
    }
}

/// Parses `--format` (any option some group offers; `jpg` is `jpeg`).
#[derive(Clone)]
struct FormatParser(Vec<String>);

impl TypedValueParser for FormatParser {
    type Value = String;

    fn parse_ref(&self, cmd: &Command, _arg: Option<&Arg>, value: &OsStr) -> Result<String, clap::Error> {
        let text = value.to_string_lossy();
        let wanted = canonical_format(&text);
        if self.0.contains(&wanted) {
            return Ok(wanted);
        }
        Err(clap::Error::raw(
            ErrorKind::InvalidValue,
            format!("invalid value '{text}' for '--format': expected one of {}\n", self.0.join(", ")),
        )
        .with_cmd(cmd))
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        Some(Box::new(self.0.iter().map(|s| PossibleValue::new(s.clone()))))
    }
}

fn value_name(def: &ParamDef) -> &'static str {
    match def.kind {
        ParamKind::Enum { .. } => "OPTION",
        ParamKind::Number { .. } => "NUMBER",
        ParamKind::ByteSize { .. } => "SIZE",
        ParamKind::Bool { .. } => "ON|OFF",
    }
}

/// Help line: the definition's sentence plus range and default.
fn param_help(def: &ParamDef) -> String {
    let default = def.display(def.default_value());
    let range = match def.kind {
        ParamKind::Number { min, max, unit, .. } => {
            let unit = if unit.is_empty() { String::new() } else { format!(" {unit}") };
            format!("{min}–{max}{unit}; ")
        }
        _ => String::new(),
    };
    let help = def.help.trim_end_matches('.');
    if help.is_empty() { format!("[{range}default: {default}]") } else { format!("{help} [{range}default: {default}]") }
}

fn heading(flag: &ParamFlag, schema: &SchemaDoc) -> String {
    match flag.scope {
        FlagScope::All => "Settings".to_owned(),
        FlagScope::Group(id) => {
            let name = schema.groups.iter().find(|g| g.id == id).map_or(id, |g| g.display_name);
            format!("{name} settings")
        }
        FlagScope::Codec(id) => {
            let name = schema.codecs.iter().find(|c| c.id == id).map_or(id, |c| c.display_name);
            format!("{name} settings")
        }
    }
}

/// Ids of every settings flag ([`settings_args`]).
fn settings_ids(schema: &SchemaDoc) -> Vec<String> {
    let mut ids: Vec<String> = param_flags(schema).into_iter().map(|f| f.long).collect();
    ids.extend(["format".to_owned(), "overwrite".to_owned()]);
    ids
}

/// The settings flags shared by the batch command and `watch`.
fn settings_args(schema: &SchemaDoc) -> Vec<Arg> {
    let mut args = Vec::new();
    for flag in param_flags(schema) {
        let mut arg = Arg::new(flag.long.clone())
            .long(flag.long.clone())
            .value_name(value_name(&flag.def))
            .value_parser(ParamParser(flag.def))
            .action(ArgAction::Set)
            .help(param_help(&flag.def))
            .help_heading(heading(&flag, schema));
        if flag.scope != FlagScope::All {
            arg = arg.hide_short_help(true).hide_possible_values(false);
        }
        args.push(arg);
    }
    let formats = format_options(schema);
    args.push(
        Arg::new("format")
            .long("format")
            .value_name("FORMAT")
            .value_parser(FormatParser(formats))
            .help("Convert to this format wherever a group offers it (webp, avif, opus, woff2, …); keep never converts")
            .help_heading("Settings"),
    );
    args.push(
        Arg::new("overwrite")
            .long("overwrite")
            .action(ArgAction::SetTrue)
            .conflicts_with(common::OUTPUT.flag_key())
            .help("Replace the originals, moving them to the Trash (same as --output overwrite)")
            .help_heading("Settings"),
    );
    args
}

fn json_arg() -> Arg {
    Arg::new("json")
        .long("json")
        .action(ArgAction::SetTrue)
        .help("Print one JSON object per file and a summary, one per line (NDJSON)")
}

fn silent_arg() -> Arg {
    Arg::new("silent").long("silent").action(ArgAction::SetTrue).help("Print nothing except errors")
}

const AFTER_HELP: &str = "\
Results are written beside the originals as name.lighter.ext unless --overwrite is given.
Exit status: 0 done, 1 usage or setup error, 2 some files failed (with --fail-on-error),
3 nothing to compress.
Run `lighter --help` for every group and codec setting.";

const AFTER_LONG_HELP: &str = "\
Results are written beside the originals as name.lighter.ext unless --overwrite is given.
Settings given here apply to this run only; `lighter config set` changes the defaults.
Exit status: 0 done, 1 usage or setup error, 2 some files failed (with --fail-on-error),
3 nothing to compress.";

/// The whole command line for this registry.
pub fn command(schema: &SchemaDoc) -> Command {
    Command::new("lighter")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Make files lighter: images, documents, video, audio and more, compressed locally")
        .override_usage(
            "lighter [OPTIONS] <PATH>...\n       lighter --stdin --format <FORMAT> > OUT\n       lighter <COMMAND>",
        )
        .after_help(AFTER_HELP)
        .after_long_help(AFTER_LONG_HELP)
        .args_conflicts_with_subcommands(true)
        .max_term_width(110)
        .arg(
            Arg::new("paths")
                .value_name("PATH")
                .num_args(0..)
                .value_parser(value_parser!(PathBuf))
                .help("Files and folders to compress (folders are walked)"),
        )
        .args(settings_args(schema))
        .arg(json_arg())
        .arg(
            Arg::new("fail-on-error")
                .long("fail-on-error")
                .action(ArgAction::SetTrue)
                .help("Exit with status 2 when any file fails"),
        )
        .arg(silent_arg())
        .arg(
            Arg::new("stdin")
                .long("stdin")
                .action(ArgAction::SetTrue)
                .conflicts_with_all(["paths", "from-list", "from-shell", "uri"])
                .help("Read one file from standard input and write the result to standard output"),
        )
        .arg(
            Arg::new("from-list")
                .long("from-list")
                .value_name("FILE")
                .value_parser(value_parser!(PathBuf))
                .conflicts_with_all(["paths", "from-shell", "uri"])
                .help_heading("File manager integration")
                .help(
                    "Compress the paths listed in FILE (UTF-8, one per line) in the background; \
                     with settings flags it runs on its own instead of joining a running batch",
                ),
        )
        .arg(
            Arg::new("from-shell")
                .long("from-shell")
                .action(ArgAction::SetTrue)
                .requires("paths")
                .conflicts_with("uri")
                .help_heading("File manager integration")
                .help("Compress PATHs like the context menu does: join a running batch or start one"),
        )
        .arg(
            Arg::new("mode")
                .long("mode")
                .value_name("MODE")
                .value_parser(["app", "background", "instant", "aggressive", "slab"])
                .requires("menu")
                .help_heading("File manager integration")
                .help("app: open in Lighter; background: compress silently with Global Defaults; aggressive: Aggressive intensity [default: the [shell] mode setting]"),
        )
        .arg(
            Arg::new("shell-action")
                .long("shell-action")
                .value_name("ACTION")
                .value_parser([
                    "default",
                    "aggressive",
                    "open",
                    "gif",
                    "mp3",
                    "opus",
                    "webp",
                    "jpeg",
                    "png",
                    "pdf",
                    "combine_pdf",
                    "pdf_png",
                    "pdf_jpeg",
                ])
                .requires("menu")
                .help_heading("File manager integration")
                .help("Per-type context menu action (gif, mp3, opus, webp, jpeg, png, pdf, combine_pdf, pdf_png, pdf_jpeg)"),
        )
        .arg(
            Arg::new("toast")
                .long("toast")
                .action(ArgAction::SetTrue)
                .requires("menu")
                .help_heading("File manager integration")
                .help("Show the notification with Undo and Open even when run from a terminal"),
        )
        .arg(
            Arg::new("no-toast")
                .long("no-toast")
                .action(ArgAction::SetTrue)
                .conflicts_with("toast")
                .requires("notifying")
                .help_heading("File manager integration")
                .help("Never show the notification (it is shown when no terminal is attached)"),
        )
        .arg(
            Arg::new("uri")
                .long("uri")
                .value_name("URI")
                .conflicts_with_all(std::iter::once("paths".to_owned()).chain(settings_ids(schema)))
                .help_heading("File manager integration")
                .help("Handle lighter://undo/<session> or lighter://open/<session> (notification buttons)"),
        )
        // Context-menu input, which `--mode` and `--toast` belong to.
        .group(ArgGroup::new("menu").args(["from-list", "from-shell"]).multiple(true))
        // Whatever can end in a notification.
        .group(ArgGroup::new("notifying").args(["from-list", "from-shell", "uri"]).multiple(true))
        .subcommand(watch_command(schema))
        .subcommand(serve_command())
        .subcommand(
            Command::new("completions").about("Print shell completions").arg(
                Arg::new("shell")
                    .required(true)
                    .value_name("SHELL")
                    .value_parser(["bash", "zsh", "fish", "powershell"]),
            ),
        )
        .subcommand(shell_command())
        .subcommand(Command::new("update").about(
            "Show how to update this installation: the release page, the file to download and the command to run",
        ))
        .subcommand(config_command())
        .subcommand(
            Command::new("undo")
                .about("Put originals back from the Trash and remove the outputs of a batch")
                .arg(Arg::new("session").value_name("SESSION").help("Session id [default: the latest batch]"))
                .arg(
                    Arg::new("list")
                        .long("list")
                        .action(ArgAction::SetTrue)
                        .conflicts_with("session")
                        .help("List the batches that can be undone"),
                ),
        )
        .subcommand(
            Command::new("app").about("Open the Lighter app, optionally with files").arg(
                Arg::new("paths").value_name("PATH").num_args(0..).value_parser(value_parser!(PathBuf)),
            ),
        )
}

fn watch_command(schema: &SchemaDoc) -> Command {
    Command::new("watch")
        .about("Compress files as they appear or change in a folder")
        .after_help(
            "Files already in the folder are left alone; run `lighter <DIR>` once for those.\n\
             Lighter's own outputs and temp files are never compressed again.",
        )
        .max_term_width(110)
        .arg(
            Arg::new("dir")
                .value_name("DIR")
                .required(true)
                .value_parser(value_parser!(PathBuf))
                .help("Folder to watch, including its subfolders"),
        )
        .args(settings_args(schema))
        .arg(json_arg())
        .arg(silent_arg())
}

fn serve_command() -> Command {
    Command::new("serve")
        .about("Serve the Lighter web mirror and HTTP API")
        .arg(
            Arg::new("bind")
                .long("bind")
                .value_name("ADDR")
                .default_value("127.0.0.1:8080")
                .help("Address and port to listen on (a bare port means 127.0.0.1)"),
        )
        .arg(
            Arg::new("auth-token")
                .long("auth-token")
                .value_name("TOKEN")
                .env("LIGHTER_AUTH_TOKEN")
                .hide_env_values(true)
                .help("Require `Authorization: Bearer <TOKEN>` on the API; needed to serve beyond this machine"),
        )
        .arg(
            Arg::new("allow-unauthenticated-remote")
                .long("allow-unauthenticated-remote")
                .action(ArgAction::SetTrue)
                .help("Serve on a non-loopback address without a token (anyone who reaches it can use it)"),
        )
}

/// `lighter shell`: the flags installers and login hooks pass.
fn shell_command() -> Command {
    let quiet = || {
        Arg::new("quiet")
            .long("quiet")
            .action(ArgAction::SetTrue)
            .help("Print nothing unless something fails (errors go to standard error and the shell log)")
    };
    let all_users = || {
        Arg::new("all-users").long("all-users").action(ArgAction::SetTrue).help(
            "Every account of this PC instead of yours (Windows per-machine installs; needs administrator rights)",
        )
    };
    Command::new("shell")
        .about("Add or remove Make Lighter in the file manager's context menu")
        .subcommand_required(true)
        .subcommand(
            Command::new("install").about("Add Make Lighter to the context menu").arg(quiet()).arg(all_users()).arg(
                Arg::new("if-missing").long("if-missing").action(ArgAction::SetTrue).conflicts_with("all-users").help(
                    "Add only what is missing, and nothing if `lighter shell uninstall` removed it \
                         (for login and first-launch setup)",
                ),
            ),
        )
        .subcommand(
            Command::new("uninstall").about("Remove everything `shell install` added").arg(quiet()).arg(all_users()),
        )
        .subcommand(
            Command::new("status").about("Show what is installed").arg(
                Arg::new("check")
                    .long("check")
                    .action(ArgAction::SetTrue)
                    .help("Exit 0 if installed, 3 if not, without printing"),
            ),
        )
}

fn config_command() -> Command {
    let key = || {
        Arg::new("key")
            .value_name("KEY")
            .help("A setting: intensity, images.format, png.level, shell.mode, performance.workers, …")
    };
    Command::new("config")
        .about("Read and change Global Defaults (config.toml)")
        .subcommand_required(true)
        .subcommand(Command::new("get").about("Show one setting, or every setting that is set").arg(key()))
        .subcommand(
            Command::new("set")
                .about("Change a setting")
                .arg(key().required(true))
                .arg(Arg::new("value").value_name("VALUE").required(true).allow_hyphen_values(true)),
        )
        .subcommand(
            Command::new("reset")
                .about("Return a setting to its default")
                .arg(key().required_unless_present("all"))
                .arg(
                    Arg::new("all")
                        .long("all")
                        .action(ArgAction::SetTrue)
                        .conflicts_with("key")
                        .help("Reset every setting"),
                ),
        )
        .subcommand(Command::new("path").about("Print where config.toml lives"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_registry::{CodecSchema, GroupSchema};

    const FORMAT: ParamDef = ParamDef::new(
        "format",
        "FORMAT",
        ParamKind::Enum { options: &["Auto", "Keep", "WebP", "JPEG", "GIF"], default_idx: 0 },
    );
    const LEVEL: ParamDef =
        ParamDef::new("level", "LEVEL", ParamKind::Number { min: 1.0, max: 6.0, step: 1.0, default: 4.0, unit: "" });

    fn schema() -> SchemaDoc {
        SchemaDoc {
            common: common::COMMON.to_vec(),
            groups: vec![GroupSchema { id: "images", display_name: "Images", params: vec![FORMAT] }],
            codecs: vec![CodecSchema {
                id: "png",
                display_name: "PNG",
                group: "images",
                extensions: vec!["png"],
                params: vec![LEVEL],
            }],
        }
    }

    #[test]
    fn flags_cover_common_group_and_codec_params() {
        let flags = param_flags(&schema());
        let longs: Vec<&str> = flags.iter().map(|f| f.long.as_str()).collect();
        assert!(longs.contains(&"max-size"));
        assert!(longs.contains(&"images.max-size"));
        assert!(longs.contains(&"images.format"));
        assert!(longs.contains(&"png.level"));
        assert_eq!(format_options(&schema()), ["auto", "keep", "webp", "jpeg", "gif"]);
    }

    #[test]
    fn generated_command_parses_dynamic_flags() {
        let cmd = command(&schema());
        cmd.clone().debug_assert();
        let m = cmd
            .try_get_matches_from(["lighter", "--images.format", "WebP", "--png.level", "9", "--max-size", "2MB", "a"])
            .expect("parses");
        assert_eq!(m.get_one::<ParamValue>("images.format"), Some(&ParamValue::Enum(2)));
        assert_eq!(m.get_one::<ParamValue>("png.level"), Some(&ParamValue::Number(6.0)));
        assert_eq!(m.get_one::<ParamValue>("max-size"), Some(&ParamValue::ByteSize(Some(2_000_000))));
        let err = command(&schema()).try_get_matches_from(["lighter", "--intensity", "extreme", "a"]).unwrap_err();
        assert!(err.to_string().contains("lossless, balanced, aggressive"), "{err}");
    }

    #[test]
    fn flags_that_would_be_ignored_are_refused() {
        let parse = |args: &[&str]| command(&schema()).try_get_matches_from([&["lighter"], args].concat());
        // A notification link takes no settings, and context-menu options need a context-menu
        // input: refusing beats silently doing something else.
        for refused in [
            &["--uri", "lighter://undo/ab", "--overwrite"][..],
            &["--uri", "lighter://undo/ab", "--images.format", "webp"],
            &["--mode", "aggressive", "a.png"],
            &["--toast", "a.png"],
            &["--no-toast", "a.png"],
            &["--overwrite", "--output", "beside", "a.png"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?} is refused");
        }
        for accepted in [
            &["--from-list", "f.list"][..],
            &["--from-list", "f.list", "--mode", "aggressive", "--no-toast"],
            &["--from-shell", "--toast", "--overwrite", "a.png"],
            &["--uri", "lighter://undo/ab", "--no-toast"],
            &["--overwrite", "--json", "a.png"],
        ] {
            assert!(parse(accepted).is_ok(), "{accepted:?}: {:?}", parse(accepted).err());
        }
    }

    #[test]
    fn no_portable_registration_command() {
        assert!(command(&schema()).try_get_matches_from(["lighter", "shell", "menu", "enable"]).is_err());
    }

    #[test]
    fn shell_flags_the_installers_pass_are_accepted() {
        let parse = |args: &[&str]| command(&schema()).try_get_matches_from([&["lighter"], args].concat());
        for accepted in [
            &["shell", "install", "--quiet"][..],
            &["shell", "install", "--all-users", "--quiet"],
            &["shell", "install", "--quiet", "--if-missing"],
            &["shell", "uninstall", "--quiet"],
            &["shell", "uninstall", "--all-users", "--quiet"],
            &["shell", "status"],
            &["update"],
        ] {
            assert!(parse(accepted).is_ok(), "{accepted:?}: {:?}", parse(accepted).err());
        }
        for refused in [
            // Login setup is per user; a per-machine install always registers.
            &["shell", "install", "--all-users", "--if-missing"][..],
            &["shell", "uninstall", "--if-missing"],
            &["shell", "status", "--quiet"],
            &["update", "--all-users"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?} is refused");
        }
        let m = parse(&["shell", "install", "--quiet", "--if-missing"]).unwrap();
        let (_, install) = m.subcommand().unwrap().1.subcommand().unwrap();
        assert!(install.get_flag("quiet") && install.get_flag("if-missing") && !install.get_flag("all-users"));
    }

    #[test]
    fn format_spellings() {
        assert_eq!(canonical_format("JPG"), "jpeg");
        assert_eq!(canonical_format(".webp"), "webp");
        let m = command(&schema()).try_get_matches_from(["lighter", "--format", "jpg", "a"]).expect("parses");
        assert_eq!(m.get_one::<String>("format").map(String::as_str), Some("jpeg"));
        let gif = command(&schema()).try_get_matches_from(["lighter", "--format", ".GIF", "a"]).unwrap();
        assert_eq!(gif.get_one::<String>("format").map(String::as_str), Some("gif"));
        assert!(command(&schema()).try_get_matches_from(["lighter", "--format", "unknown", "a"]).is_err());
    }
}
