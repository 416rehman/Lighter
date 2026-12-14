//! Shell settings: what a click on `Make Lighter` does and whether the command opens a submenu.
//!
//! The source of truth is the `[shell]` table of the global config (`%APPDATA%\Lighter\config.toml`,
//! or `config.toml` in `LIGHTER_CONFIG_DIR`), the same file Global Defaults → Shell writes. The
//! DLL reads it directly with the small parser below instead of a registry mirror, so there is
//! nothing to keep in sync and a change applies to the very next right-click:
//!
//! ```toml
//! [shell]
//! mode = "app"       # app | background
//! submenu = false
//! ```
//!
//! Values are read exactly as `lighter-core` reads them (mode names case-insensitively), so the
//! menu and Global Defaults never disagree. Anything unreadable falls back to the default for
//! that key; a broken config never hides or breaks the menu.

#[cfg(test)]
use lighter_plugin_sdk::ParamKind;
use lighter_plugin_sdk::common::shell::{self as sdk_shell};

use crate::extensions::SelectionGroup;

pub use lighter_plugin_sdk::common::shell::ShellAction;

/// What a shell invocation asks the running instance (or the batch process) to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShellMode {
    /// Optimize in the background with Global Defaults and report through one toast.
    Instant,
    /// Like `Instant` with the Aggressive intensity.
    Aggressive,
    /// Open (or focus) the app pre-loaded with the selection.
    #[default]
    Slab,
}

impl ShellMode {
    /// Wire name used by the IPC `open` message and `lighter --from-list --mode`.
    pub fn as_str(self) -> &'static str {
        match self {
            ShellMode::Instant => "instant",
            ShellMode::Aggressive => "aggressive",
            ShellMode::Slab => "slab",
        }
    }

    /// A configured default mode, read like `lighter-core` reads it. `Aggressive` is a submenu
    /// entry only.
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "app" | "slab" => Some(ShellMode::Slab),
            "background" | "instant" => Some(ShellMode::Instant),
            _ => None,
        }
    }
}

/// Effective shell settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShellSettings {
    /// Action of the top-level `Make Lighter` command.
    pub mode: ShellMode,
    /// Show `Lighter ▸ Make Lighter / Make Lighter (Aggressive) / Open in Lighter…` instead of
    /// the single command.
    pub submenu: bool,
    /// Right-click action override when selecting video files only.
    pub video_action: ShellAction,
    /// Right-click action override when selecting image files only.
    pub image_action: ShellAction,
    /// Right-click action override when selecting document files only.
    pub doc_action: ShellAction,
    /// Right-click action override when selecting audio files only.
    pub audio_action: ShellAction,
}

/// `ParamDef`s for the Global Defaults → Shell tab. Their keys are the `[shell]` keys this module
/// reads, so the UI, the CLI (`--shell.mode`) and the DLL agree on one contract.
pub mod params {
    pub use lighter_plugin_sdk::common::shell::{
        AUDIO_ACTION, DOC_ACTION, IMAGE_ACTION, MODE, SHELL, SUBMENU, VIDEO_ACTION,
    };
}

/// Config files larger than this are not parsed; the defaults apply.
pub const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// Arrays and inline tables nested deeper than this count as malformed, which bounds the
/// parser's recursion on hostile input.
const MAX_NESTING: usize = 32;

impl ShellSettings {
    /// Reads the shell settings from TOML text in one linear pass: a `[shell]` table, a
    /// `shell = { ... }` inline table or dotted `shell.mode` keys, as `lighter-core` accepts them.
    /// Never fails: a line that does not parse is skipped, and keys that are missing or hold
    /// unexpected values keep their defaults.
    pub fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        let mut parser = Parser { rest: text, settings: ShellSettings::default() };
        parser.document();
        parser.settings
    }

    /// Per-type action configured for a homogeneous selection group.
    pub fn action_for(self, group: Option<SelectionGroup>) -> ShellAction {
        match group {
            Some(SelectionGroup::Video) => self.video_action,
            Some(SelectionGroup::Image) => self.image_action,
            Some(SelectionGroup::Doc) => self.doc_action,
            Some(SelectionGroup::Audio) => self.audio_action,
            None => ShellAction::Default,
        }
    }

    /// Resolves effective mode and optional `--shell-action` slug for a selection group.
    pub fn resolve_action(self, group: Option<SelectionGroup>) -> (ShellMode, Option<&'static str>) {
        match self.action_for(group) {
            ShellAction::Default => (self.mode, None),
            ShellAction::Aggressive => (ShellMode::Aggressive, None),
            ShellAction::Open => (ShellMode::Slab, None),
            custom => (ShellMode::Instant, Some(custom.as_str())),
        }
    }

    fn assign(&mut self, name: &str, value: &Value) {
        match (name, value) {
            ("mode", Value::Str(s)) => {
                if let Some(mode) = ShellMode::parse(s) {
                    self.mode = mode;
                }
            }
            ("submenu", Value::Bool(b)) => self.submenu = *b,
            ("video_action", Value::Str(s)) => {
                if let Some(action) = ShellAction::parse_for(&sdk_shell::VIDEO_ACTIONS, s) {
                    self.video_action = action;
                }
            }
            ("image_action", Value::Str(s)) => {
                if let Some(action) = ShellAction::parse_for(&sdk_shell::IMAGE_ACTIONS, s) {
                    self.image_action = action;
                }
            }
            ("doc_action", Value::Str(s)) => {
                if let Some(action) = ShellAction::parse_for(&sdk_shell::DOC_ACTIONS, s) {
                    self.doc_action = action;
                }
            }
            ("audio_action", Value::Str(s)) => {
                if let Some(action) = ShellAction::parse_for(&sdk_shell::AUDIO_ACTIONS, s) {
                    self.audio_action = action;
                }
            }
            _ => {}
        }
    }
}

enum Value {
    Str(String),
    Bool(bool),
    Other,
}

/// Where a key lands. Only `shell` and its direct keys matter, so tables are tracked by this
/// instead of by their full key path, which keeps hostile headers and keys from costing more
/// than their own length.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Root,
    Shell,
    Elsewhere,
}

impl Scope {
    fn enter(self, name: &str) -> Scope {
        match (self, name) {
            (Scope::Root, "shell") => Scope::Shell,
            _ => Scope::Elsewhere,
        }
    }
}

/// A forgiving single-pass reader for the TOML subset that can carry the shell settings. It
/// understands every value form well enough to step over it (multi-line strings, nested arrays
/// and inline tables), so their contents are never mistaken for keys or headers.
struct Parser<'a> {
    rest: &'a str,
    settings: ShellSettings,
}

impl Parser<'_> {
    fn document(&mut self) {
        let mut scope = Scope::Root;
        loop {
            self.skip_trivia();
            let Some(c) = self.peek() else { return };
            let before = self.settings;
            let parsed = if c == '[' {
                scope = self.header();
                true
            } else {
                self.key_value(scope)
            };
            if !(parsed && self.line_end()) {
                // Nothing from a line that does not parse completely counts.
                self.settings = before;
                self.skip_line();
            }
        }
    }

    /// `[a.b]`; arrays of tables (`[[a]]`) and malformed headers own no keys this parser reads.
    fn header(&mut self) -> Scope {
        self.bump();
        let array = self.eat('[');
        let Some(key) = self.key() else { return Scope::Elsewhere };
        let closed = self.eat(']') && (!array || self.eat(']'));
        if array || !closed {
            return Scope::Elsewhere;
        }
        key.iter().fold(Scope::Root, |scope, part| scope.enter(part))
    }

    fn key_value(&mut self, scope: Scope) -> bool {
        let Some(mut key) = self.key() else { return false };
        self.skip_ws();
        if !self.eat('=') {
            return false;
        }
        self.skip_ws();
        let Some(name) = key.pop() else { return false };
        let parent = key.iter().fold(scope, |scope, part| scope.enter(part));
        self.value(parent, &name, 0)
    }

    /// Parses the value of `name` in `scope`, applying it when it is a shell setting.
    fn value(&mut self, scope: Scope, name: &str, depth: usize) -> bool {
        if depth > MAX_NESTING {
            return false;
        }
        let value = match self.peek() {
            Some('"') if self.rest.starts_with(r#"""""#) => self.multi_line_basic_string().map(Value::Str),
            Some('\'') if self.rest.starts_with("'''") => self.multi_line_literal_string().map(Value::Str),
            Some('"') => self.basic_string().map(Value::Str),
            Some('\'') => self.literal_string().map(Value::Str),
            Some('[') => return self.array(depth),
            Some('{') => return self.inline_table(scope.enter(name), depth),
            Some(_) => self.bare_value(),
            None => None,
        };
        let Some(value) = value else { return false };
        if scope == Scope::Shell {
            self.settings.assign(name, &value);
        }
        true
    }

    fn array(&mut self, depth: usize) -> bool {
        self.bump();
        loop {
            self.skip_trivia();
            if self.eat(']') {
                return true;
            }
            if !self.value(Scope::Elsewhere, "", depth + 1) {
                return false;
            }
            self.skip_trivia();
            if self.eat(']') {
                return true;
            }
            if !self.eat(',') {
                return false;
            }
        }
    }

    /// `{ a = 1, b.c = "x" }`, also spread over several lines as TOML 1.1 allows.
    fn inline_table(&mut self, scope: Scope, depth: usize) -> bool {
        self.bump();
        loop {
            self.skip_trivia();
            if self.eat('}') {
                return true;
            }
            let Some(mut key) = self.key() else { return false };
            self.skip_ws();
            if !self.eat('=') {
                return false;
            }
            self.skip_ws();
            let Some(name) = key.pop() else { return false };
            let parent = key.iter().fold(scope, |scope, part| scope.enter(part));
            if !self.value(parent, &name, depth + 1) {
                return false;
            }
            self.skip_trivia();
            if self.eat('}') {
                return true;
            }
            if !self.eat(',') {
                return false;
            }
        }
    }

    /// Booleans, numbers and dates; only booleans matter here.
    fn bare_value(&mut self) -> Option<Value> {
        let len = self
            .rest
            .find(|c: char| c.is_whitespace() || matches!(c, ',' | ']' | '}' | '#'))
            .unwrap_or(self.rest.len());
        if len == 0 {
            return None;
        }
        let (token, rest) = self.rest.split_at(len);
        self.rest = rest;
        Some(match token {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::Other,
        })
    }

    /// A dotted key of bare (`a-b_c1`) and quoted segments. Keys are case-sensitive, as in TOML.
    fn key(&mut self) -> Option<Vec<String>> {
        let mut parts = Vec::new();
        loop {
            self.skip_ws();
            let part = match self.peek()? {
                '"' => self.basic_string()?,
                '\'' => self.literal_string()?,
                _ => {
                    let len = self
                        .rest
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                        .unwrap_or(self.rest.len());
                    if len == 0 {
                        return None;
                    }
                    let (bare, rest) = self.rest.split_at(len);
                    self.rest = rest;
                    bare.to_owned()
                }
            };
            parts.push(part);
            self.skip_ws();
            if !self.eat('.') {
                return Some(parts);
            }
        }
    }

    /// `"..."` on one line; a line break ends it as malformed, so one stray quote cannot
    /// swallow the rest of the file.
    fn basic_string(&mut self) -> Option<String> {
        self.bump();
        let mut out = String::new();
        loop {
            if self.rest.starts_with(['\n', '\r']) {
                return None;
            }
            match self.bump()? {
                '"' => return Some(out),
                '\\' => out.push(self.escape()?),
                c => out.push(c),
            }
        }
    }

    /// `"""..."""`: escapes, a line-ending backslash that trims the following whitespace, and
    /// up to two quotes right before the closing delimiter that belong to the content.
    fn multi_line_basic_string(&mut self) -> Option<String> {
        self.rest = &self.rest[3..];
        self.skip_newline();
        let mut out = String::new();
        loop {
            if let Some(after) = self.rest.strip_prefix(r#"""""#) {
                self.rest = after;
                for _ in 0..2 {
                    if self.eat('"') {
                        out.push('"');
                    }
                }
                return Some(out);
            }
            match self.bump()? {
                '\\' if self.peek().is_some_and(char::is_whitespace) => {
                    self.rest = self.rest.trim_start_matches(char::is_whitespace);
                }
                '\\' => out.push(self.escape()?),
                c => out.push(c),
            }
        }
    }

    /// The character after a backslash.
    fn escape(&mut self) -> Option<char> {
        if self.rest.starts_with(['\n', '\r']) {
            return None;
        }
        Some(match self.bump()? {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'e' => '\u{1b}',
            '"' => '"',
            '\\' => '\\',
            'u' => self.unicode_escape(4)?,
            'U' => self.unicode_escape(8)?,
            _ => return None,
        })
    }

    fn unicode_escape(&mut self, digits: usize) -> Option<char> {
        let hex = self.rest.get(..digits).filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))?;
        let code = u32::from_str_radix(hex, 16).ok()?;
        self.rest = &self.rest[digits..];
        char::from_u32(code)
    }

    /// `'...'` on one line.
    fn literal_string(&mut self) -> Option<String> {
        self.bump();
        let end = self.rest.find(['\'', '\n', '\r'])?;
        let (body, rest) = self.rest.split_at(end);
        self.rest = rest.strip_prefix('\'')?;
        Some(body.to_owned())
    }

    /// `'''...'''`, found with one forward search.
    fn multi_line_literal_string(&mut self) -> Option<String> {
        self.rest = &self.rest[3..];
        self.skip_newline();
        let end = self.rest.find("'''")?;
        let extra = self.rest[end + 3..].bytes().take_while(|&b| b == b'\'').count().min(2);
        let body = self.rest[..end + extra].to_owned();
        self.rest = &self.rest[end + 3 + extra..];
        Some(body)
    }

    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.rest = &self.rest[c.len_utf8()..];
        Some(c)
    }

    fn eat(&mut self, c: char) -> bool {
        match self.rest.strip_prefix(c) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn skip_ws(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t']);
    }

    fn skip_newline(&mut self) {
        if !self.eat('\n') && self.eat('\r') {
            self.eat('\n');
        }
    }

    /// Whitespace, line breaks and comments.
    fn skip_trivia(&mut self) {
        loop {
            self.rest = self.rest.trim_start_matches([' ', '\t', '\r', '\n']);
            if !self.rest.starts_with('#') {
                return;
            }
            let end = self.rest.find('\n').unwrap_or(self.rest.len());
            self.rest = &self.rest[end..];
        }
    }

    /// Whether only whitespace and a comment remain on the current line.
    fn line_end(&mut self) -> bool {
        self.skip_ws();
        if self.rest.starts_with('#') {
            let end = self.rest.find('\n').unwrap_or(self.rest.len());
            self.rest = &self.rest[end..];
        }
        self.rest.is_empty() || self.rest.starts_with(['\n', '\r'])
    }

    fn skip_line(&mut self) {
        self.rest = self.rest.find('\n').map_or("", |end| &self.rest[end + 1..]);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn parse(text: &str) -> ShellSettings {
        ShellSettings::parse(text)
    }

    const BACKGROUND_SUBMENU: ShellSettings = ShellSettings {
        mode: ShellMode::Instant,
        submenu: true,
        video_action: ShellAction::Default,
        image_action: ShellAction::Default,
        doc_action: ShellAction::Default,
        audio_action: ShellAction::Default,
    };

    #[test]
    fn defaults_when_absent() {
        assert_eq!(parse(""), ShellSettings::default());
        assert_eq!(parse("[images]\nmode = \"Background\"\n"), ShellSettings::default());
        assert_eq!(
            ShellSettings::default(),
            ShellSettings { mode: ShellMode::Slab, submenu: false, ..ShellSettings::default() }
        );
    }

    /// What `lighter-core` writes (Global Defaults → Shell, `lighter config set`).
    #[test]
    fn reads_what_the_app_writes() {
        let text = "intensity = \"balanced\"\n\n[images]\nformat = \"webp\"\n\n[codec.png]\nlevel = 4\n\n\
                    [shell]\nmode = \"background\"\nsubmenu = true\n\n[performance]\nworkers = 6\n";
        assert_eq!(parse(text), BACKGROUND_SUBMENU);
        assert_eq!(parse(&text.replace('\n', "\r\n")), BACKGROUND_SUBMENU, "CRLF");
        assert_eq!(parse(&format!("\u{FEFF}{text}")), BACKGROUND_SUBMENU, "byte order mark");
    }

    #[test]
    fn reads_the_shell_table() {
        let s = parse(
            "# Lighter\n[all]\nintensity = \"Balanced\"\n\n[shell]\nmode = \"Background\" # silent\nsubmenu = true\n",
        );
        assert_eq!(s, BACKGROUND_SUBMENU);
        let s = parse("[ shell ] # comment\nMODE = 'background'\nmode=' slab '\nsubmenu = true");
        assert_eq!(
            s,
            ShellSettings { mode: ShellMode::Slab, submenu: true, ..ShellSettings::default() },
            "keys are case-sensitive"
        );
        let s = parse("[\"shell\"]\n\"mode\" = \"BACKGROUND\"\n'submenu' = false\n");
        assert_eq!(s, ShellSettings { mode: ShellMode::Instant, submenu: false, ..ShellSettings::default() });
        assert_eq!(parse("[shell]\nmode = \"app\"\n").mode, ShellMode::Slab);
    }

    #[test]
    fn reads_dotted_keys_and_inline_tables() {
        assert_eq!(parse("shell.submenu = true\nshell.mode = \"background\""), BACKGROUND_SUBMENU);
        assert!(parse("shell . submenu = true").submenu);
        assert!(!parse("[other]\nshell.submenu = true").submenu);
        assert_eq!(parse("shell = { mode = \"background\", submenu = true }"), BACKGROUND_SUBMENU);
        assert_eq!(parse("shell = {\n  mode = \"background\", # TOML 1.1\n  submenu = true,\n}\n"), BACKGROUND_SUBMENU);
        assert_eq!(parse("[x]\nshell = { mode = \"background\" }\n"), ShellSettings::default(), "x.shell is not shell");
        let s = parse("shell = { other = { mode = \"background\" }, submenu = true }");
        assert_eq!(s, ShellSettings { mode: ShellMode::Slab, submenu: true, ..ShellSettings::default() });
        assert!(!parse("[[shell]]\nsubmenu = true").submenu, "an array of tables is not the table");
        assert!(!parse("[shell.sub]\nsubmenu = true").submenu);
    }

    #[test]
    fn values_never_leak_keys_or_headers() {
        let text = "[notes]\ntext = \"\"\"\n[shell]\nsubmenu = true\n\"\"\"\nlist = [\n  \"[shell]\",\n  'submenu = true', # ]\n  [[1], {a = \"]\"}],\n]\n\
                    raw = '''\n[shell]\nsubmenu = true'''\n[shell]\nmode = \"background\"\n";
        assert_eq!(parse(text), ShellSettings { mode: ShellMode::Instant, submenu: false, ..ShellSettings::default() });
        let text = "[shell]\nformats = { a = \"]\", b = [1, 2] }\nsubmenu = true\n";
        assert!(parse(text).submenu);
        let text = "[shell]\nnote = \"\"\"quote \\\"\"\" inside, \\\n   continued\"\"\"\"\nsubmenu = true\n";
        assert!(parse(text).submenu, "escaped delimiters and extra closing quotes");
    }

    #[test]
    fn broken_lines_are_skipped_alone() {
        let s = parse("[shell]\nmode = \"background\nsubmenu = true\n");
        assert_eq!(
            s,
            ShellSettings { mode: ShellMode::Slab, submenu: true, ..ShellSettings::default() },
            "an unterminated string ends at its line"
        );
        let s = parse("[shell]\nmode = \"background\\\nsubmenu = true\n");
        assert!(s.submenu, "a trailing backslash does not reach into the next line");
        let s = parse(
            "[shell]\nmode = 'background\nsubmenu = true\nmode = \"background\" trailing\nsubmenu = false true\n",
        );
        assert_eq!(
            s,
            ShellSettings { mode: ShellMode::Slab, submenu: true, ..ShellSettings::default() },
            "a line with trailing junk is dropped whole"
        );
        assert!(!parse("[shell\nsubmenu = true").submenu, "keys under a broken header are not read");
    }

    #[test]
    fn reads_and_resolves_per_type_actions() {
        let s = parse(
            "[shell]\nvideo_action = \"gif\"\nimage_action = \"combine_pdf\"\ndoc_action = \"pdf_png\"\naudio_action = \"mp3\"\n",
        );
        assert_eq!(s.video_action, ShellAction::Gif);
        assert_eq!(s.image_action, ShellAction::CombinePdf);
        assert_eq!(s.doc_action, ShellAction::PdfPng);
        assert_eq!(s.audio_action, ShellAction::Mp3);
        assert_eq!(s.resolve_action(Some(SelectionGroup::Video)), (ShellMode::Instant, Some("gif")));
        assert_eq!(s.resolve_action(Some(SelectionGroup::Image)), (ShellMode::Instant, Some("combine_pdf")));
        assert_eq!(s.resolve_action(Some(SelectionGroup::Doc)), (ShellMode::Instant, Some("pdf_png")));
        assert_eq!(s.resolve_action(Some(SelectionGroup::Audio)), (ShellMode::Instant, Some("mp3")));
        assert_eq!(s.resolve_action(None), (ShellMode::Slab, None));
        let open_s = parse("[shell]\nvideo_action = \"open\"\nimage_action = \"aggressive\"\n");
        assert_eq!(open_s.resolve_action(Some(SelectionGroup::Video)), (ShellMode::Slab, None));
        assert_eq!(open_s.resolve_action(Some(SelectionGroup::Image)), (ShellMode::Aggressive, None));
    }

    /// Exactly the values `lighter-core` accepts, so the menu and Global Defaults never disagree.
    #[test]
    fn invalid_values_keep_defaults() {
        let s = parse("[shell]\nmode = 42\nsubmenu = \"maybe\"\nmode = \"\\q\"\nsubmenu = 1\nsubmenu = \"true\"\n");
        assert_eq!(s, ShellSettings::default());
        let s = parse("[shell]\nmode = \"aggressive\"\nmode = \"open\"\n");
        assert_eq!(s.mode, ShellMode::Slab, "only app and background (plus legacy aliases) are configurable");
        let s = parse("[shell]\nmode = \"Background\"\nmode = \"bogus\"\n");
        assert_eq!(s.mode, ShellMode::Instant, "unknown values do not reset an earlier valid one");
    }

    #[test]
    fn escapes() {
        assert_eq!(parse("[shell]\nmode = \"\\u0062ackground\"").mode, ShellMode::Instant);
        assert_eq!(parse("[shell]\nmode = \"\\U00000062ackground\"").mode, ShellMode::Instant);
        assert_eq!(parse("[shell]\nmode = \"\\u+062ackground\"").mode, ShellMode::Slab, "hex digits only");
        assert!(parse("[shell]\nmode = \"\\uD800\"\nsubmenu = true").submenu, "a surrogate escape is malformed");
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let alphabet: Vec<char> = "[]{}\"'=#.,\\\n\r \tshellmodesubmenutrue\u{e9}\u{1F600}uU0123".chars().collect();
        for _ in 0..20_000 {
            let len = (seed % 96) as usize;
            let text: String = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    alphabet[(seed % alphabet.len() as u64) as usize]
                })
                .collect();
            let _ = parse(&text);
        }
        for text in
            ["[shell]\nmode = \"\\u12", "[shell]\nmode = \"\"\"unterminated", "[shell", "x = '''", "\"", "=", "["]
        {
            let _ = parse(text);
        }
    }

    /// Explorer reads this on every right-click: hostile files up to the size cap must cost
    /// linear time and bounded stack, not hang or crash the shell.
    #[test]
    fn hostile_files_parse_in_linear_time() {
        let size = MAX_CONFIG_BYTES as usize;
        let cases = [
            ("unterminated multi-line string", format!("x = \"\"\"\n{}", "a\n".repeat(size / 2))),
            ("unterminated literal block", format!("x = '''\n{}", "a\n".repeat(size / 2))),
            ("deep arrays", format!("x = {}", "[".repeat(size))),
            ("deep inline tables", "x = { a = ".repeat(size / 10)),
            (
                "long header and many keys",
                format!("[shell.{}]\n{}", "a.".repeat(size / 4), "b = 1\n".repeat(size / 12)),
            ),
            ("long quoted header", format!("[shell.\"{}\"]\n{}", "a".repeat(size / 2), "b = 1\n".repeat(size / 12))),
            ("many comments", "# [shell]\n".repeat(size / 10)),
            ("many escapes", format!("x = \"{}\"", "\\u0041".repeat(size / 6))),
            ("one long line", "a".repeat(size)),
        ];
        for (name, text) in cases {
            let started = Instant::now();
            assert_eq!(parse(&text), ShellSettings::default(), "{name}");
            let elapsed = started.elapsed();
            assert!(elapsed < Duration::from_secs(2), "{name}: {elapsed:?}");
        }
    }

    #[test]
    fn params_match_the_parser() {
        assert_eq!(params::SHELL.len(), 6);
        assert_eq!(params::MODE.key, "mode");
        assert_eq!(params::SUBMENU.key, "submenu");
        if let ParamKind::Enum { options, .. } = params::MODE.kind {
            for option in options {
                assert!(ShellMode::parse(option).is_some(), "{option}");
            }
        } else {
            panic!("mode is an enum");
        }
        for (def, opts) in [
            (params::VIDEO_ACTION, &sdk_shell::VIDEO_ACTIONS[..]),
            (params::IMAGE_ACTION, &sdk_shell::IMAGE_ACTIONS[..]),
            (params::DOC_ACTION, &sdk_shell::DOC_ACTIONS[..]),
            (params::AUDIO_ACTION, &sdk_shell::AUDIO_ACTIONS[..]),
        ] {
            if let ParamKind::Enum { options, .. } = def.kind {
                for option in options {
                    assert!(ShellAction::parse_for(opts, option).is_some(), "{option}");
                }
            } else {
                panic!("{} must be an enum", def.key);
            }
        }
    }
}
