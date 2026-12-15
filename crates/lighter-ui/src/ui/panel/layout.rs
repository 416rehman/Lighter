//! Where everything in the compartment goes: measured widths feed the rung
//! and tab solvers of `layout::compartment`, and the result is a flat list of texts, rules,
//! hit targets and focus stops in compartment coordinates (y from the divider).

#[path = "file_header.rs"]
mod file_header;

use lighter_plugin_sdk::ParamKind;
use lighter_plugin_sdk::bytesize::{format_count_grouped, format_count_short};

use super::FileTab;
use super::filter::{CHIPS_PER_PAGE, Filter};
#[path = "file_layout.rs"]
mod file_layout;
use super::{AboutItem, FileResult, Stop, Target};
use super::{controls, icons};
use crate::backend::{About, FileIndex, Setting, SurfaceKind};
use crate::layout::Rect;
use crate::layout::compartment::{self as plan, ParamWidths, Rung, RungLayout, ScopeWidths, TabsForm};
use crate::layout::labels::{line_box, text_size};
use crate::text::TextSystem;
use crate::theme::{TextStyle, geometry, typo};

/// Side padding; content width is `W − 40`.
pub const PAD: f32 = 20.0;
/// Baselines below the divider at t = 1 (renders 09, 10, 12): labels 34, values 58.
const LABEL_BASE: f32 = 34.0;
const VALUE_BASE: f32 = 58.0;
/// One more parameter row (label + value block and the 20 row gap).
const ROW: f32 = 63.0;
/// The header's own line (R3 and down).
const HEADER_LINE: f32 = 34.0;
/// The global header's `hairline_1` rule, and the tabs' own line above it.
const RULE: f32 = 61.0;
const TABS_LINE: f32 = 29.0;
/// `Reset` / `Inherit` sit 20 after the title (renders 09, 10).
const BUTTON_GAP: f32 = 20.0;
/// Between the options of a strip and between tabs.
const STRIP_GAP: f32 = 20.0;
/// Between type chips (render 11).
const CHIP_GAP: f32 = 14.0;
/// Filter row: 45 tall, input baseline 28; render 11's one-line row baseline 22 below its rule.
const FILTER_ROW: f32 = 45.0;
const FILTER_BASE: f32 = 28.0;
const ONE_LINE_BASE: f32 = 22.0;
/// `LABEL: value`: the value 6 after the colon; separators 14 tall.
const PAIR_GAP: f32 = 6.0;
const SEPARATOR: f32 = 14.0;
/// The filter input never gets narrower (the placeholder shortens first).
const INPUT_MIN: f32 = 160.0;
/// Text buttons are at least this tall to hit (mouse); touch targets 44.
const TARGET_MIN: f32 = 24.0;
/// Strip items reach 10 past their word on each side.
const STRIP_REACH: f32 = 10.0;

/// The text faces of the compartment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// Labels and headers: 11/500/+0.08em uppercase.
    Label,
    /// Label style keeping its case: `Reset`, `Apply · 4,210 files`, file names in headers.
    LabelCase,
    /// Selected file name and its measured sizes.
    FileName,
    FileDetail,
    /// Words: Inter 16.
    Value,
    /// Numbers and sizes: JetBrains Mono 16.
    Mono,
}

/// Faces at one text scale.
#[derive(Clone, Copy, Debug)]
pub struct Faces {
    pub label: TextStyle,
    pub label_case: TextStyle,
    pub file_name: TextStyle,
    pub file_detail: TextStyle,
    pub value: TextStyle,
    pub mono: TextStyle,
}

impl Faces {
    pub fn new(t: f32) -> Faces {
        let label = typo::LABEL.scaled(t);
        Faces {
            label,
            label_case: TextStyle { uppercase: false, ..label },
            file_name: TextStyle { weight: 500, ..typo::VALUE.with_size(18.).scaled(t) },
            file_detail: typo::BODY.scaled(t),
            value: typo::VALUE.scaled(t),
            mono: typo::VALUE_MONO.scaled(t),
        }
    }

    pub fn style(&self, face: Face) -> &TextStyle {
        match face {
            Face::Label => &self.label,
            Face::LabelCase => &self.label_case,
            Face::FileName => &self.file_name,
            Face::FileDetail => &self.file_detail,
            Face::Value => &self.value,
            Face::Mono => &self.mono,
        }
    }
}

/// How a text is inked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ink {
    Primary,
    Warning,
    Saved,
    Detail,
    Muted,
    Unavailable,
    /// A text button: muted, primary while hovered or focused, 0.3 when disabled.
    Button {
        enabled: bool,
    },
}

/// What a text shows, beyond its string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Plain,
    FileIcon(SurfaceKind),
    MenuItem,
    /// A parameter's value (replaced by the edit field while typing into it).
    Value(usize),
    /// The `VERSION` value (crossfades with `Copied`).
    Version,
    /// The filter input's text or placeholder.
    Input,
}

/// One run of text, positioned in compartment coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct Text {
    pub text: String,
    pub face: Face,
    pub x: f32,
    pub baseline: f32,
    pub ink: Ink,
    pub role: Role,
    /// Hovering or focusing this target brightens buttons.
    pub target: Option<Target>,
    /// Drawn as `[text]`, the brackets pulled 1 px toward the word.
    pub bracket: bool,
    /// Stagger column (content fades in 24 ms apart per column).
    pub column: u16,
}

/// A scope's measured contents and the parts of each column.
#[derive(Clone, Debug)]
struct Column {
    key: &'static str,
    enabled: bool,
    kind: ColumnKind,
    label: String,
    value: String,
    face: Face,
    ink: Ink,
    /// Width of the widest text the value can show (cycles never move the row).
    value_w: f32,
    label_w: f32,
    /// Option strip: each option's word and width, and which is selected.
    strip: Option<Strip>,
    /// The scope sets the value (` •` follows it).
    marker: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColumnKind {
    Param(usize),
    About(AboutItem),
}

#[derive(Clone, Debug)]
struct Strip {
    words: Vec<(String, f32)>,
    selected: Option<usize>,
    width: f32,
}

/// The finished layout.
#[derive(Clone, Debug, Default)]
pub struct Layout {
    pub file_pages: usize,
    pub timeline: Option<Rect>,
    pub resize_selected: Option<usize>,
    pub resize_summary: Option<String>,
    pub resize_crop: Option<f32>,
    pub tab_line: Option<Rect>,
    pub texts: Vec<Text>,
    /// Horizontal rules `[x0, x1, y]`: the global header rule (`hairline_1`) and the filter
    /// rule (`hairline_3`), with their colour.
    pub rules: Vec<([f32; 3], bool)>,
    /// One-line row separators `[x, y0, y1]` (`hairline_3`).
    pub separators: Vec<[f32; 3]>,
    pub hits: Vec<(Target, Rect)>,
    /// File action popup bounds, in the same coordinate space as its targets.
    pub menu: Option<Rect>,
    /// Label rectangles for parameter explanations, outside the clickable area.
    pub labels: Vec<(usize, Rect)>,
    /// Focus stops in Tab order with the rect their underline goes under.
    pub stops: Vec<(Stop, Rect)>,
    /// Value boxes of the parameters: `(param, rect, baseline)` (scrub track, edit caret).
    pub values: Vec<(usize, Rect, f32)>,
    /// The filter input: its box and baseline.
    pub input: Option<(Rect, f32)>,
    /// Chips shown besides the selected one (`+N` pages by this many).
    pub chips_shown: usize,
    /// Shown chip indices in order (keyboard moves through them).
    pub chip_order: Vec<usize>,
    /// Chips behind the `+N` button.
    pub chips_hidden: usize,
    /// The tab `+N` selects.
    pub next_hidden_tab: Option<usize>,
    /// Hidden parameter rows while the compartment pages (`+N` shows the next ones).
    pub hidden: usize,
    pub height: f32,
    /// Header and first row: what must show without paging.
    pub h_min: f32,
    pub rung: Option<Rung>,
    pub tabs_form: Option<TabsForm>,
}

/// Everything the layout reads.
pub struct Input<'a> {
    pub width: f32,
    pub t: f32,
    pub touch: bool,
    /// Shown compartment height when it pages, else `None`.
    pub visible_h: Option<f32>,
    pub what: What<'a>,
    /// Last frame's rung and tabs form (hysteresis).
    pub rung: Option<Rung>,
    pub tabs_form: Option<TabsForm>,
    /// First parameter row shown while paging.
    pub page: usize,
}

/// The scope being laid out.
pub enum What<'a> {
    /// SESSION · … or FILE · …: `file` carries the file's name and error.
    Scope { header: &'a Header, rows: &'a [Setting], overrides: bool, pending: Option<u64>, status: Option<&'a str> },
    Global {
        tabs: &'a [String],
        tab: usize,
        header: &'a Header,
        rows: &'a [Setting],
        overrides: bool,
        about: Option<&'a About>,
        formats: &'a [(String, Vec<String>)],
        status: Option<&'a str>,
    },
    Filter {
        filter: &'a Filter,
        files: u64,
        header: &'a Header,
        rows: &'a [Setting],
        overrides: bool,
        pending: Option<u64>,
        status: Option<&'a str>,
    },
}

/// Source information stays visible before, during and after processing.
#[derive(Clone, Debug, PartialEq)]
pub struct FileSummary {
    pub kind: SurfaceKind,
    pub name: String,
    pub bytes_in: u64,
    pub bytes_out: Option<u64>,
    pub state: Option<crate::backend::RunState>,
    pub original_size: Option<(u32, u32)>,
    pub saved_size: Option<(u32, u32)>,
}

/// A session or file header.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Header {
    pub(super) plan: super::file::PlanView,
    pub(super) has_document_plan: bool,
    pub(super) copy_only: bool,
    pub(super) output_folder: Option<String>,
    /// The sources behind the selection's “N results +” action, and their total output count.
    pub(super) saved_sources: Vec<FileIndex>,
    pub(super) saved_count: usize,
    pub(super) pending_here: bool,
    pub(super) document_error: Option<String>,
    pub tab: FileTab,
    pub duration: u64,
    pub file: Option<FileSummary>,
    pub more: bool,
    /// `SESSION · DOCS (100)` or `FILE · ` (label style, upper case).
    pub title: String,
    /// The file name after `FILE · `, case kept.
    pub name: Option<String>,
    /// `Inherit` (file) or `Reset` (session).
    pub button: &'static str,
    /// Full error message. Only the drawn summary is shortened.
    pub error: Option<String>,
    /// A committed disk result or the unchanged original.
    pub result: Option<FileResult>,
    pub original: Option<FileResult>,
    /// True for File, Global media tabs, and multi-select scopes that use category tabs.
    pub categorized: bool,
    /// True when showing File-only tabs (Trim and Pages).
    pub allow_file_tabs: bool,
    /// True in Global Defaults (auto-saved, footer Reset only).
    pub is_global: bool,
    /// State-based rerun button label when no draft edits are pending.
    pub rerun_label: Option<&'static str>,
    /// True when two or more image files are selected.
    pub can_combine_pdf: bool,
    /// Category tabs with un-applied pending edits.
    pub pending_tabs: [bool; 6],
    /// Destination or operation for a single-file draft.
    pub pending_action: Option<String>,
    /// Multi-select group sub-tabs (`(label, has_pending)`).
    pub group_tabs: Vec<(String, bool)>,
    pub group_tab: usize,
}

impl Header {
    pub(super) fn visual_trim(&self) -> bool {
        self.file.as_ref().is_some_and(|f| matches!(f.kind, SurfaceKind::Video | SurfaceKind::Image))
    }

    pub(super) fn visible_error(&self) -> Option<&str> {
        self.document_error.as_deref().or(self.error.as_deref())
    }

    pub(super) fn svg(&self) -> bool {
        self.name
            .as_deref()
            .and_then(|name| name.rsplit_once('.'))
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz"))
    }

    pub(super) fn document_tab(&self) -> bool {
        self.tab == FileTab::Pages
            || (self.tab == FileTab::Convert
                && self
                    .name
                    .as_deref()
                    .and_then(|n| n.rsplit_once('.'))
                    .is_some_and(|(_, ext)| codec_docs::convert::FORMATS.iter().any(|f| ext.eq_ignore_ascii_case(f))))
    }
}

/// Line-box growth over t = 1: label 11 → 14, value 16 → 20.
fn growth(t: f32) -> (f32, f32) {
    let t = f64::from(t);
    ((line_box(text_size(11.0, t)) - 14.0) as f32, (line_box(text_size(16.0, t)) - 20.0) as f32)
}

/// Measures with a cache-backed text system.
struct Measure<'a> {
    text: &'a mut TextSystem,
    faces: Faces,
}

impl Measure<'_> {
    fn w(&mut self, s: &str, face: Face) -> f32 {
        self.text.measure(s, self.faces.style(face))
    }

    /// `[word]` minus the 1 px each bracket is pulled in.
    fn bracketed(&mut self, word: f32, face: Face) -> f32 {
        word + self.w("[", face) + self.w("]", face) - 2.0
    }

    /// `s` cut in the middle with `…` to fit `max` (unchanged when it fits).
    fn middle(&mut self, s: &str, face: Face, max: f32) -> String {
        if self.w(s, face) <= max {
            return s.to_owned();
        }
        let chars: Vec<char> = s.chars().collect();
        let (mut lo, mut hi) = (0usize, chars.len());
        let cut = |keep: usize| -> String {
            let head = keep.div_ceil(2);
            let tail = keep / 2;
            let mut out: String = chars[..head].iter().collect();
            out.push('\u{2026}');
            out.extend(&chars[chars.len() - tail..]);
            out
        };
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.w(&cut(mid), face) <= max { lo = mid } else { hi = mid - 1 }
        }
        cut(lo)
    }

    /// `s` cut at the end with `…` to fit `max`.
    fn end(&mut self, s: &str, face: Face, max: f32) -> String {
        if self.w(s, face) <= max {
            return s.to_owned();
        }
        let chars: Vec<char> = s.chars().collect();
        let (mut lo, mut hi) = (0usize, chars.len());
        let cut = |keep: usize| -> String { chars[..keep].iter().chain(std::iter::once(&'\u{2026}')).collect() };
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.w(&cut(mid), face) <= max { lo = mid } else { hi = mid - 1 }
        }
        cut(lo)
    }
}

/// File settings cycle through enum options. Session settings show the first eligible
/// enum as a strip. Global settings consider only the first two enums. Booleans always
/// get strips here, while the single-line filter row cycles every control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Budget {
    File,
    Session,
    Global,
}

fn strip_budget(rows: &[Setting], budget: Budget) -> Vec<bool> {
    let mut enums_seen = 0;
    let mut session_used = false;
    rows.iter()
        .map(|r| match r.def.kind {
            ParamKind::Bool { .. } => true,
            ParamKind::Enum { .. } => {
                enums_seen += 1;
                match budget {
                    Budget::File => false,
                    Budget::Session if !session_used && controls::strip_candidate(&r.def) => {
                        session_used = true;
                        true
                    }
                    Budget::Session => false,
                    Budget::Global => enums_seen <= 2 && controls::strip_candidate(&r.def),
                }
            }
            _ => false,
        })
        .collect()
}

/// Measures the columns of a parameter scope.
fn param_columns(m: &mut Measure<'_>, rows: &[Setting], budget: Budget, global: bool) -> Vec<Column> {
    let strips = strip_budget(rows, budget);
    let marker_w = if global { 0.0 } else { m.w(" \u{2022}", Face::Value) };
    let mut columns: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let face = if controls::is_mono(&r.def) { Face::Mono } else { Face::Value };
            let enabled = controls::available(rows, i);
            let explicit = r.explicit && !global;
            let ink = if (global || explicit) && !controls::is_unset(r.value) && !r.mixed {
                Ink::Primary
            } else {
                Ink::Muted
            };
            let value_w = controls::row_reference_texts(r).iter().map(|s| m.w(s, face)).fold(0.0, f32::max) + marker_w;
            let strip = (strips[i] || r.def.key == "resize").then(|| {
                let words: Vec<(String, f32)> =
                    controls::options(&r.def).iter().map(|o| ((*o).to_owned(), m.w(o, face))).collect();
                let selected = if r.mixed { None } else { controls::selected(&r.def, r.value) };
                let sum: f32 = words.iter().map(|w| w.1).sum();
                let brackets = m.bracketed(0.0, face);
                let reserved = if controls::resize_control(r.def.key) { words.len() as f32 } else { 1.0 };
                let width = sum + STRIP_GAP * (words.len().max(1) - 1) as f32 + brackets * reserved + marker_w;
                Strip { words, selected, width }
            });
            Column {
                key: r.def.key,
                enabled,
                kind: ColumnKind::Param(i),
                label: r.def.label.to_owned(),
                value: if !enabled && controls::resize_control(r.def.key) {
                    "—".into()
                } else {
                    controls::row_display(r)
                },
                face,
                ink,
                value_w,
                label_w: m.w(r.def.label, Face::Label),
                strip,
                marker: explicit,
            }
        })
        .collect();
    // Keep the secondary row stable even if codec-specific settings follow it.
    columns.sort_by_key(|c| match c.key {
        "trim_start" | "trim_end" => 1,
        key if controls::resize_control(key) => 2,
        _ => 0,
    });
    columns
}

/// The About row: `VERSION 1.0.0 · LICENSE MIT or Apache-2.0 · NOTICES Open · SETTINGS Show
/// file · RELEASES Open` (NOTICES and SETTINGS only where their file exists).
fn about_columns(m: &mut Measure<'_>, about: &About, expanded: bool) -> Vec<Column> {
    let mut items: Vec<(AboutItem, &str, String, Face, Ink)> = vec![
        (AboutItem::Version, "VERSION", about.version.clone(), Face::Mono, Ink::Primary),
        (AboutItem::License, "LICENSE", about.license.clone(), Face::Value, Ink::Primary),
        (
            AboutItem::Formats,
            "FILE TYPES",
            if expanded { "Hide list" } else { "View list" }.into(),
            Face::Value,
            Ink::Button { enabled: true },
        ),
    ];
    if about.notices.is_some() {
        items.push((AboutItem::Notices, "NOTICES", "Open".into(), Face::Value, Ink::Button { enabled: true }));
    }
    if about.settings_file.is_some() {
        items.push((AboutItem::Settings, "SETTINGS", "Show file".into(), Face::Value, Ink::Button { enabled: true }));
    }
    items.push((AboutItem::Releases, "RELEASES", "Open".into(), Face::Value, Ink::Button { enabled: true }));
    items
        .into_iter()
        .map(|(item, label, value, face, ink)| {
            let mut value_w = m.w(&value, face);
            if item == AboutItem::Version {
                value_w = value_w.max(m.w(super::COPIED, Face::Value));
            }
            Column {
                key: "",
                enabled: true,
                kind: ColumnKind::About(item),
                label: label.to_owned(),
                value,
                face,
                ink,
                value_w,
                label_w: m.w(label, Face::Label),
                strip: None,
                marker: false,
            }
        })
        .collect()
}

fn primary_count(cols: &[Column]) -> usize {
    cols.iter().position(|c| controls::resize_control(c.key)).unwrap_or(cols.len())
}

/// Plan the optional geometry section independently of the main settings.
/// Only viewport width, font metrics and the fixed list of options affect
/// the plan. Disabled controls occupy exactly the same slots as active ones.
fn arrange_groups(lay: &mut RungLayout, cols: &[Column], room: f32) {
    let first = primary_count(cols);
    // Trim is a range. Avoid leaving its start on the previous line when
    // the end wraps and both fields would fit on one line.
    if first >= 2
        && cols[first - 2].key == "trim_start"
        && cols[first - 1].key == "trim_end"
        && lay.rows.len() > 1
        && lay.columns[first - 2] + lay.columns[first - 1] + lay.gap <= f64::from(room)
    {
        let last = lay.rows.len() - 1;
        if lay.rows[last].start == first - 1 {
            lay.rows[last].start -= 1;
            lay.rows[last - 1].end -= 1;
            lay.rows.retain(|r| !r.is_empty());
        }
    }
    if first == cols.len() {
        return;
    }
    if first == 0 {
        lay.rows.clear();
    }
    // The width/height pair starts a new line together on phone-sized frames.
    const MIN_GAP: f32 = 16.0;
    let resize = &cols[first..];
    let mut widths: Vec<_> = resize.iter().map(|c| c.label_w.max(c.value_w).min(room)).collect();
    let full = widths.iter().sum::<f32>() + MIN_GAP * (resize.len() - 1) as f32;
    let split = if full > room { resize.iter().position(|c| c.key == "resize_width") } else { None };
    let mut row = 0;
    for (i, c) in resize.iter().enumerate() {
        let end = split.filter(|&s| i < s).unwrap_or(resize.len());
        let gap = MIN_GAP * (i - row) as f32;
        if i > row && (Some(i) == split || widths[row..=i].iter().sum::<f32>() + gap > room) {
            lay.rows.push(first + row..first + i);
            row = i;
        }
        // Prefer the mode strip when the whole line still fits. Reserve the
        // brackets for every word, so choosing one cannot shift the others.
        let mut strip = false;
        if let Some(s) = &c.strip {
            let remaining = widths[row..end].iter().sum::<f32>() - widths[i] + MIN_GAP * (end - row - 1) as f32;
            if remaining + s.width <= room {
                widths[i] = s.width.max(widths[i]);
                strip = true;
            }
        }
        lay.columns.push(f64::from(widths[i]));
        lay.strips.push(strip);
    }
    lay.rows.push(first + row..cols.len());
}

fn widths(cols: &[Column]) -> Vec<ParamWidths> {
    cols.iter()
        .map(|c| ParamWidths {
            label: f64::from(c.label_w),
            value: f64::from(c.value_w),
            strip: c.strip.as_ref().map(|s| f64::from(s.width)),
        })
        .collect()
}

/// Hit box of a text run: its line box, at least `min` tall, centred on the text.
fn text_box(x: f32, w: f32, baseline: f32, size: f32, min: f32) -> Rect {
    let lb = (1.25 * size).round();
    let center = baseline - 0.36 * size;
    let h = lb.max(min);
    Rect::new(x, center - h * 0.5, w, h)
}

/// Builds the layout.
pub fn layout(text: &mut TextSystem, input: Input<'_>) -> Layout {
    let faces = Faces::new(input.t);
    let mut m = Measure { text, faces };
    let mut b = Builder {
        out: Layout::default(),
        faces,
        min: if input.touch { geometry::TOUCH_TARGET } else { TARGET_MIN },
        growth: growth(input.t),
        t: input.t,
        wc: (input.width - 2.0 * PAD).max(0.0),
    };
    match input.what {
        What::Scope { header, rows, overrides, pending, status } => {
            let budget = if header.categorized { Budget::File } else { Budget::Session };
            let cols = param_columns(&mut m, rows, budget, header.is_global);
            let scope = if header.categorized { plan::Scope::File } else { plan::Scope::Session };
            let result_h = b.result_row(&mut m, header, 0.0);
            if header.categorized {
                b.file_block(&mut m, &input, header, cols, overrides, pending, status, result_h);
            } else {
                let (h, h_min) =
                    b.scope_block(&mut m, &input, header, scope, cols, overrides, pending, status, result_h);
                b.out.height = h + result_h;
                b.out.h_min = h_min + result_h;
            }
        }
        What::Global { tabs, tab, header, rows, overrides, about, formats, status } => {
            let budget = if header.categorized { Budget::File } else { Budget::Global };
            let cols = match about {
                Some(a) => about_columns(&mut m, a, !formats.is_empty()),
                None => param_columns(&mut m, rows, budget, true),
            };
            b.global(&mut m, &input, tabs, tab, header, cols, overrides, status);
            if about.is_some() && !formats.is_empty() {
                b.inventory(&mut m, formats);
                if let Some(visible) = input.visible_h.filter(|&v| v < b.out.height && v > 70.) {
                    b.file_pages(&mut m, visible, input.page);
                }
            }
        }
        What::Filter { filter, files, header, rows, overrides, pending, status } => {
            b.filter(&mut m, &input, filter, files, header, rows, overrides, pending, status);
        }
    }
    if let What::Scope { header, .. } | What::Filter { header, .. } = input.what
        && header.more
    {
        b.file_menu(&mut m, header, input.visible_h);
    }
    b.out
}

struct Actions {
    label: String,
    width: f32,
    discard: f32,
}

impl Actions {
    fn measure(m: &mut Measure<'_>, pending: Option<u64>, room: f32) -> Option<Self> {
        let n = pending?;
        let mut label = match n {
            0 => "Apply all".to_owned(),
            1 => "Apply all \u{b7} 1 file".to_owned(),
            n => format!("Apply all \u{b7} {} files", format_count_grouped(n)),
        };
        let icon = icons::advance(m.faces.style(Face::LabelCase).size);
        let mut discard = icon + m.w("Discard", Face::LabelCase);
        let mut width = discard + BUTTON_GAP + icon + m.w(&label, Face::LabelCase);
        if width > room {
            label = "Apply all".to_owned();
            width = discard + BUTTON_GAP + icon + m.w(&label, Face::LabelCase);
        }
        if width > room {
            discard = 44.;
            width = 2. * discard + BUTTON_GAP;
            label.clear();
        }
        Some(Self { label, width, discard })
    }
}

struct Builder {
    out: Layout,
    faces: Faces,
    min: f32,
    growth: (f32, f32),
    t: f32,
    wc: f32,
}

impl Builder {
    fn size(&self, face: Face) -> f32 {
        self.faces.style(face).size
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        text: String,
        face: Face,
        x: f32,
        baseline: f32,
        ink: Ink,
        role: Role,
        target: Option<Target>,
        bracket: bool,
        column: u16,
    ) {
        self.out.texts.push(Text { text, face, x, baseline, ink, role, target, bracket, column });
    }

    /// A text button or action: drawn, hit, and a focus stop.
    #[allow(clippy::too_many_arguments)]
    fn button(
        &mut self,
        label: String,
        face: Face,
        x: f32,
        w: f32,
        baseline: f32,
        enabled: bool,
        target: Target,
        stop: Stop,
        column: u16,
    ) {
        let size = self.size(face);
        let reuse = target == Target::Result(crate::ui::ResultAction::UseResult);
        let pad = if reuse && !label.is_empty() { icons::RESULT_GAP } else { 0. };
        let r = text_box(x - pad, w + 2. * pad, baseline, size, self.min);
        let glyph = if reuse { icons::plus_size(size) } else { icons::size(size) };
        let left = if label.is_empty() { x + (w - glyph) * 0.5 } else { x };
        self.push(label, face, left, baseline, Ink::Button { enabled }, Role::Plain, Some(target), false, column);
        if enabled {
            self.out.hits.push((target, r));
        }
        if enabled || target == Target::Reset {
            self.out.stops.push((stop, r));
        }
    }

    fn header_buttons(&self, m: &mut Measure<'_>, h: &Header) -> (&'static str, f32) {
        let icon = icons::advance(self.size(Face::LabelCase));
        let width = icon + m.w(h.button, Face::LabelCase);
        let title = m.w(&h.title, Face::Label) + BUTTON_GAP;
        if title + width + m.w("MM…Mp4", Face::LabelCase) > self.wc {
            ("", self.min.max(icon))
        } else {
            (h.button, width)
        }
    }

    /// A header (`SESSION · DOCS (100)` / `FILE · name`) and its `Reset`/`Inherit` button at
    /// `baseline`; `name_max` caps a file name (middle-truncated). Returns the header width.
    fn header(&mut self, m: &mut Measure<'_>, h: &Header, baseline: f32, overrides: bool, name_max: f32) -> f32 {
        let title_w = m.w(&h.title, Face::Label);
        self.push(h.title.clone(), Face::Label, PAD, baseline, Ink::Primary, Role::Plain, None, false, 0);
        let mut x = PAD + title_w;
        if let Some(name) = &h.name {
            let name = m.middle(name, Face::LabelCase, name_max);
            let w = m.w(&name, Face::LabelCase);
            self.push(name, Face::LabelCase, x, baseline, Ink::Primary, Role::Plain, None, false, 0);
            x += w;
        }
        x += BUTTON_GAP;
        let (label, bw) = self.header_buttons(m, h);
        self.button(label.to_owned(), Face::LabelCase, x, bw, baseline, overrides, Target::Reset, Stop::Reset, 0);
        x += bw;
        x - PAD
    }

    fn header_width(&self, m: &mut Measure<'_>, h: &Header, name_max: f32) -> f32 {
        let (_, width) = self.header_buttons(m, h);
        let mut w = m.w(&h.title, Face::Label) + BUTTON_GAP + width;
        if let Some(name) = &h.name {
            let name = m.middle(name, Face::LabelCase, name_max);
            w += m.w(&name, Face::LabelCase);
        }
        w
    }

    fn actions(&mut self, actions: Actions, right: f32, baseline: f32, column: u16, enabled: bool) {
        let left = right - actions.width;
        let discard = if actions.label.is_empty() { "" } else { "Discard" };
        self.button(
            discard.into(),
            Face::LabelCase,
            left,
            actions.discard,
            baseline,
            enabled,
            Target::Discard,
            Stop::Discard,
            column,
        );
        let x = left + actions.discard + BUTTON_GAP;
        self.button(
            actions.label,
            Face::LabelCase,
            x,
            right - x,
            baseline,
            enabled,
            Target::Apply,
            Stop::Apply,
            column,
        );
    }

    /// A session or file scope from `top` (below the filter rule, or 0). Returns the block's
    /// height and its minimum (header and first row).
    #[allow(clippy::too_many_arguments)]
    fn scope_block(
        &mut self,
        m: &mut Measure<'_>,
        input: &Input<'_>,
        header: &Header,
        scope: plan::Scope,
        cols: Vec<Column>,
        overrides: bool,
        pending: Option<u64>,
        status: Option<&str>,
        top: f32,
    ) -> (f32, f32) {
        let (dl, _) = self.growth;
        let primary = primary_count(&cols);
        // Reserve a compact, fixed action area for grouped controls even before
        // editing. A switch must not relocate its own target or any other row.
        let grouped = primary < cols.len() || cols.iter().any(|c| c.key == "trim_start");
        let apply = Actions::measure(m, if grouped { Some(0) } else { pending }, self.wc);
        let apply_w = apply.as_ref().map(|a| a.width);
        let unlimited = f32::INFINITY;
        let mut header_w = self.header_width(m, header, unlimited);
        let mut sw = ScopeWidths {
            scope,
            header: f64::from(header_w),
            apply: apply_w.map(f64::from),
            params: widths(&cols[..primary]),
        };
        let mut lay = plan::rung_layout(&sw, f64::from(self.wc), input.rung);
        let mut name_max = unlimited;
        // A long file name middle-truncates before the header takes a line of its own.
        if header.name.is_some() && lay.rung >= Rung::R3 {
            let without = ScopeWidths { header: 0.0, ..sw.clone() };
            let r2 = plan::rung_layout(&without, f64::from(self.wc), Some(Rung::R2));
            if r2.rung <= Rung::R2 {
                let gap = r2.gap as f32;
                let room = self.wc - r2.width as f32 - gap;
                let fixed = self.header_width(m, &Header { name: Some(String::new()), ..header.clone() }, 0.0);
                let min_name = m.w("MMMMMMMMMM", Face::LabelCase);
                if room - fixed >= min_name {
                    name_max = room - fixed;
                    header_w = self.header_width(m, header, name_max);
                    sw.header = f64::from(header_w);
                    lay = plan::rung_layout(&sw, f64::from(self.wc), input.rung);
                }
            }
        }
        arrange_groups(&mut lay, &cols, self.wc);
        self.out.rung = Some(lay.rung);
        let own_line = lay.header_own_line(scope);
        let measure = self.wc;
        let right = PAD + measure;
        let header_base = top + LABEL_BASE + dl;
        // At large text scales the header and both actions can need separate lines.
        let wrap = own_line && apply_w.is_some_and(|w| header_w + BUTTON_GAP + w > measure);
        let extra = if wrap { (HEADER_LINE + dl).max(self.min) } else { 0.0 };
        if own_line && header.name.is_some() {
            let fixed = self.header_width(m, &Header { name: None, ..header.clone() }, 0.0);
            name_max = name_max.min((measure - fixed).max(0.0));
        }
        self.header(m, header, header_base, overrides, name_max);
        let rows_top = top + extra + if own_line { HEADER_LINE + dl } else { 0.0 };
        let in_row = !own_line;
        if let Some(actions) = apply {
            self.actions(actions, right, header_base + extra, if in_row { 9 } else { 0 }, pending.is_some());
        }
        let apply_room = if in_row { apply_w.map_or(0.0, |w| w + lay.gap as f32) } else { 0.0 };
        if cols.is_empty()
            && let Some(s) = status
        {
            let x = if in_row { right - apply_room - m.w(s, Face::Value) } else { PAD };
            let base = rows_top + VALUE_BASE + self.growth.0 + self.growth.1;
            self.push(s.to_owned(), Face::Value, x.max(PAD), base, Ink::Muted, Role::Plain, None, false, 1);
        }
        self.rows(m, input, &cols, &lay, rows_top, right - apply_room, lay.rung <= Rung::R2);
        let t = f64::from(self.t);
        let h = lay.height(scope, t, false) as f32;
        let h_min = plan::session_height(t, own_line, 1) as f32;
        (h + extra, h_min + extra)
    }

    /// Distribute the extra room beyond the reference layout between groups.
    /// On an ultrawide screen cap the gaps and split the remainder evenly.
    fn spacing(&self, natural: f32, gaps: usize, base: f32) -> (f32, f32) {
        let extra = (self.wc - natural.max(plan::MEASURE_MIN as f32)).max(0.0);
        let spread = extra.min(280.0 * self.t * gaps as f32);
        (base + spread / gaps.max(1) as f32, (extra - spread) * 0.5)
    }

    /// Parameter rows from `rows_top`: flush right to `right` when `flush`, else from the left
    /// inset; pages when the compartment shows less than all rows.
    #[allow(clippy::too_many_arguments)]
    fn rows(
        &mut self,
        m: &mut Measure<'_>,
        input: &Input<'_>,
        cols: &[Column],
        lay: &RungLayout,
        rows_top: f32,
        right: f32,
        flush: bool,
    ) {
        let (dl, dv) = self.growth;
        let header = !matches!(input.what, What::Global { .. });
        let first = primary_count(cols);
        let gaps = first.saturating_sub(1) + usize::from(header);
        let (gap, offset) = self.spacing(lay.width as f32, gaps, lay.gap as f32);
        let n_rows = lay.rows.len();
        let file = self.out.tab_line.is_some();
        let page = if !file && n_rows > 1 { input.page % n_rows } else { 0 };
        let mut y = rows_top;
        let mut last: Option<(f32, f32)> = None;
        let mut shown_params = 0usize;
        for (k, range) in lay.rows.iter().enumerate().skip(page) {
            let bottom = y + VALUE_BASE + dl + dv + 8.0;
            if !file
                && let Some(v) = input.visible_h
                && k > page
                && bottom > v
            {
                break;
            }
            let widths: Vec<f32> = range.clone().map(|i| lay.columns[i] as f32).collect();
            let secondary = range.start >= first && !range.is_empty();
            let count = widths.len().saturating_sub(1);
            let sum = widths.iter().sum::<f32>();
            let gap = if secondary {
                ((self.wc - sum) / count.max(1) as f32).clamp(0.0, 180.0 * self.t)
            } else if flush {
                gap
            } else {
                lay.gap as f32
            };
            let trim_pair =
                range.len() >= 2 && cols[range.end - 2].key == "trim_start" && cols[range.end - 1].key == "trim_end";
            let trim_gap = gap.min(24.0 * self.t);
            let total = sum + gap * count as f32 - if trim_pair { gap - trim_gap } else { 0.0 };
            let mut x = if secondary {
                if range.start == first && k > page {
                    self.out.rules.push(([PAD, PAD + self.wc, y + 10.0], false));
                }
                PAD + ((self.wc - total) * 0.5).max(0.0)
            } else if flush {
                right - offset - total
            } else {
                PAD
            };
            let label_base = y + LABEL_BASE + dl;
            let value_base = y + VALUE_BASE + dl + dv;
            for (j, i) in range.clone().enumerate() {
                let col_w = widths[j];
                if j > 0 {
                    let before = if trim_pair && i == range.end - 1 { trim_gap } else { gap };
                    if cols[i].key == "trim_start" || cols[i - 1].key == "resize" {
                        let sx = x + before * 0.5;
                        self.out.separators.push([sx, label_base - self.faces.label.size, value_base + 3.0]);
                    }
                    x += before;
                }
                let truncate = lay.rung == Rung::R6 || secondary;
                self.column(m, &cols[i], x, col_w, label_base, value_base, lay.strips[i], truncate, i);
                x += col_w;
                shown_params += 1;
            }
            last = Some((x, value_base));
            y += ROW + dl + dv;
        }
        let hidden = cols.len().saturating_sub(shown_params);
        self.out.hidden = hidden;
        if hidden > 0
            && let Some((x, base)) = last
        {
            let more = format!("+{hidden}");
            let w = m.w(&more, Face::Value);
            let x = (x + gap).min(PAD + self.wc - w);
            self.button(more, Face::Value, x, w, base, true, Target::More, Stop::More, 9);
        }
    }

    /// One parameter or About column at `x`.
    #[allow(clippy::too_many_arguments)]
    fn column(
        &mut self,
        m: &mut Measure<'_>,
        c: &Column,
        x: f32,
        col_w: f32,
        label_base: f32,
        value_base: f32,
        strip: bool,
        truncate: bool,
        index: usize,
    ) {
        let column = (index + 1).min(u16::MAX as usize) as u16;
        let label = if truncate { m.middle(&c.label, Face::Label, col_w) } else { c.label.clone() };
        let label_ink = if c.enabled { Ink::Primary } else { Ink::Unavailable };
        self.push(label, Face::Label, x, label_base, label_ink, Role::Plain, None, false, column);
        if c.key == "resize" && strip {
            let caption = match c.value.as_str() {
                "Off" => "Original dimensions",
                "Percent" => "Scale both sides",
                "Fit" => "Keep whole frame",
                "Crop" => "Trim edges to fill",
                _ => "",
            };
            let start = c.label_w + 14.0;
            if start + m.w(caption, Face::LabelCase) <= col_w {
                self.push(
                    caption.into(),
                    Face::LabelCase,
                    x + start,
                    label_base,
                    Ink::Muted,
                    Role::Plain,
                    None,
                    false,
                    column,
                );
            }
        }
        let size = self.size(c.face);
        match c.kind {
            ColumnKind::Param(p) => {
                self.out.labels.push((p, text_box(x, c.label_w.min(col_w), label_base, self.faces.label.size, 0.0)));
                let value_box = text_box(x, col_w, value_base, size, self.min);
                if !c.enabled {
                    // A disabled value still explains what the mode would do on hover.
                    self.out.labels.push((p, value_box));
                }
                if let (true, Some(s)) = (strip, &c.strip) {
                    let mut ox = x;
                    for (o, (word, w)) in s.words.iter().enumerate() {
                        let selected = s.selected == Some(o);
                        let fixed = controls::resize_control(c.key);
                        let word_w = *w;
                        let w = if selected || fixed { m.bracketed(word_w, c.face) } else { word_w };
                        let ink = if !c.enabled {
                            Ink::Unavailable
                        } else if selected {
                            c.ink
                        } else {
                            Ink::Button { enabled: true }
                        };
                        let target = Target::Option(p, o);
                        let tx = if fixed && !selected { ox + (w - word_w) * 0.5 } else { ox };
                        self.push(
                            word.clone(),
                            c.face,
                            tx,
                            value_base,
                            ink,
                            Role::Plain,
                            c.enabled.then_some(target),
                            selected,
                            column,
                        );
                        if c.enabled {
                            let hit = text_box(ox - STRIP_REACH, w + 2.0 * STRIP_REACH, value_base, size, self.min);
                            self.out.hits.push((target, hit));
                        }
                        ox += w + STRIP_GAP;
                    }
                    if c.marker && c.enabled {
                        self.push(
                            "\u{2022}".into(),
                            Face::Value,
                            ox - STRIP_GAP + m.w(" ", Face::Value),
                            value_base,
                            Ink::Primary,
                            Role::Plain,
                            None,
                            false,
                            column,
                        );
                    }
                } else {
                    let value = if truncate { m.middle(&c.value, c.face, col_w) } else { c.value.clone() };
                    let w = m.w(&value, c.face);
                    let target = Target::Value(p);
                    let ink = if c.enabled { c.ink } else { Ink::Unavailable };
                    self.push(
                        value,
                        c.face,
                        x,
                        value_base,
                        ink,
                        Role::Value(p),
                        c.enabled.then_some(target),
                        false,
                        column,
                    );
                    if c.marker && c.enabled {
                        let mx = x + w + m.w(" ", Face::Value);
                        self.push(
                            "\u{2022}".into(),
                            Face::Value,
                            mx,
                            value_base,
                            Ink::Primary,
                            Role::Plain,
                            None,
                            false,
                            column,
                        );
                    }
                    if c.enabled {
                        self.out.hits.push((target, value_box));
                    }
                }
                self.out.values.push((p, Rect::new(x, value_box.y, col_w, value_box.h), value_base));
                self.out.stops.push((Stop::Param(p), Rect::new(x, value_box.y, col_w, value_box.h)));
            }
            ColumnKind::About(item) => {
                let value = if truncate { m.middle(&c.value, c.face, col_w) } else { c.value.clone() };
                let w = m.w(&value, c.face);
                match item {
                    AboutItem::License => {
                        self.push(value, c.face, x, value_base, c.ink, Role::Plain, None, false, column);
                    }
                    AboutItem::Version => {
                        let target = Target::About(item);
                        let r = text_box(x, col_w, value_base, size, self.min);
                        self.push(value, c.face, x, value_base, c.ink, Role::Version, Some(target), false, column);
                        self.out.hits.push((target, r));
                        self.out.stops.push((Stop::About(item), Rect::new(x, r.y, w, r.h)));
                    }
                    _ => self.button(
                        value,
                        c.face,
                        x,
                        w,
                        value_base,
                        true,
                        Target::About(item),
                        Stop::About(item),
                        column,
                    ),
                }
            }
        }
    }

    fn inventory(&mut self, m: &mut Measure<'_>, formats: &[(String, Vec<String>)]) {
        let start = self.out.height;
        self.out.rules.push(([PAD, PAD + self.wc, start], false));
        let step = (self.size(Face::FileDetail) * 1.55).ceil();
        let mut y = start;
        for (group, extensions) in formats {
            y += step + 8.;
            let title = format!("{}  ·  {}", group.to_uppercase(), extensions.len());
            let mut x = PAD + m.w(&title, Face::Label).max(102.) + 18.;
            self.push(title, Face::Label, PAD, y, Ink::Muted, Role::Plain, None, false, 0);
            let wrap = if self.wc < 330. { PAD } else { x };
            for ext in extensions {
                let width = m.w(ext, Face::FileDetail);
                if x + width > PAD + self.wc {
                    y += step;
                    x = wrap;
                }
                self.push(ext.clone(), Face::FileDetail, x, y, Ink::Detail, Role::Plain, None, false, 0);
                x += width + 13.;
            }
        }
        self.out.height = y + 18.;
    }

    /// Global defaults and About share the same title and navigation.
    #[allow(clippy::too_many_arguments)]
    fn global(
        &mut self,
        m: &mut Measure<'_>,
        input: &Input<'_>,
        tabs: &[String],
        tab: usize,
        header: &Header,
        cols: Vec<Column>,
        overrides: bool,
        status: Option<&str>,
    ) {
        let (dl, _dv) = self.growth;
        let sw = ScopeWidths {
            scope: plan::Scope::Global,
            header: 0.0,
            apply: None,
            params: widths(&cols[..primary_count(&cols)]),
        };
        let mut lay = plan::rung_layout(&sw, f64::from(self.wc), input.rung);
        arrange_groups(&mut lay, &cols, self.wc);
        self.out.rung = Some(lay.rung);
        let measure = self.wc;
        let title = "GLOBAL DEFAULTS";
        let title_w = m.w(title, Face::Label);
        let base = LABEL_BASE + dl;
        self.push(title.into(), Face::Label, PAD, base, Ink::Primary, Role::Plain, None, false, 0);
        let caption = "Auto-saved for future files";
        let caption_w = m.w(caption, Face::LabelCase);
        let (caption_x, extra, title_w) = if title_w + BUTTON_GAP + caption_w <= self.wc {
            (PAD + title_w + BUTTON_GAP, 0.0, title_w + BUTTON_GAP + caption_w)
        } else {
            (PAD, TABS_LINE + dl, title_w.max(caption_w))
        };
        let caption = if caption_w > self.wc { "Auto-saved" } else { caption };
        let base = base + extra;
        self.push(caption.into(), Face::LabelCase, caption_x, base, Ink::Muted, Role::Plain, None, false, 0);
        // Tabs: the active one bracketed.
        let tab_ws: Vec<f32> = tabs
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let w = m.w(l, Face::Value);
                if i == tab { m.bracketed(w, Face::Value) } else { w }
            })
            .collect();
        let more_ref = format!("+{}", tabs.len());
        let more_w = m.w(&more_ref, Face::Value);
        let tl = plan::tabs_layout(
            f64::from(title_w),
            &tab_ws.iter().map(|&w| f64::from(w)).collect::<Vec<_>>(),
            tab,
            f64::from(self.wc),
            f64::from(more_w),
            input.tabs_form,
        );
        self.out.tabs_form = Some(tl.form);
        let own_line = tl.own_line();
        let tabs_base = if own_line { base + TABS_LINE + dl } else { base };
        let gaps = tl.shown.len().saturating_sub(1) as f32;
        let shown_w = tl.shown.iter().map(|&i| tab_ws[i]).sum::<f32>() + STRIP_GAP * gaps;
        let tab_extra = if own_line || tl.hidden > 0 {
            0.0
        } else {
            let free = measure - title_w - plan::GAP_WIDE as f32 - shown_w;
            let surplus = (measure - plan::MEASURE_MIN as f32).min(free).max(0.0);
            (surplus / gaps.max(1.0)).min(24.0 * self.t)
        };
        let mut x = if own_line { PAD } else { PAD + measure - shown_w - tab_extra * gaps };
        let size = self.size(Face::Value);
        let mut tabs_rect: Option<Rect> = None;
        for &i in &tl.shown {
            let active = i == tab;
            let w = tab_ws[i];
            let target = Target::Tab(i);
            let ink = if active { Ink::Primary } else { Ink::Button { enabled: true } };
            self.push(tabs[i].clone(), Face::Value, x, tabs_base, ink, Role::Plain, Some(target), active, 0);
            let hit = text_box(x - STRIP_REACH, w + 2.0 * STRIP_REACH, tabs_base, size, self.min);
            self.out.hits.push((target, hit));
            if active {
                tabs_rect = Some(text_box(x, w, tabs_base, size, 0.0));
            }
            x += w + STRIP_GAP + tab_extra;
        }
        if let Some(r) = tabs_rect {
            self.out.stops.push((Stop::Tabs, r));
        }
        if tl.hidden > 0 {
            let more = format!("+{}", tl.hidden);
            let w = m.w(&more, Face::Value);
            let last = tl.shown.last().copied().unwrap_or(0);
            self.out.next_hidden_tab =
                (1..=tabs.len()).map(|k| (last + k) % tabs.len()).find(|i| !tl.shown.contains(i));
            self.push(
                more,
                Face::Value,
                x,
                tabs_base,
                Ink::Button { enabled: true },
                Role::Plain,
                Some(Target::TabMore),
                false,
                0,
            );
            self.out.hits.push((Target::TabMore, text_box(x, w, tabs_base, size, self.min)));
        }
        let rule_y = RULE + dl + extra + if own_line { TABS_LINE + dl } else { 0.0 };
        self.out.rules.push(([PAD, PAD + measure, rule_y], false));
        if header.categorized {
            self.file_block(m, input, header, cols, overrides, None, status, rule_y);
            return;
        }
        if cols.is_empty()
            && let Some(s) = status
        {
            let vb = rule_y + VALUE_BASE + self.growth.0 + self.growth.1;
            self.push(s.to_owned(), Face::Value, PAD, vb, Ink::Muted, Role::Plain, None, false, 1);
        }
        let is_resettable = !cols.is_empty() && !matches!(input.what, What::Global { about: Some(_), .. });
        self.rows(m, input, &cols, &lay, rule_y, PAD + measure, lay.rung <= Rung::R2);
        let t = f64::from(self.t);
        let base_h = lay.height(plan::Scope::Global, t, own_line) as f32 + extra;
        if is_resettable {
            let face = Face::FileDetail;
            let size = self.size(face);
            let icon = icons::advance(size);
            let w = icon + m.w("Reset", face);
            let fh = self.min.max(size * 1.25 + 16.) + 10.;
            self.out.rules.push(([PAD, PAD + measure, base_h], true));
            self.button(
                "Reset".into(),
                face,
                PAD + measure - w,
                w,
                base_h + fh * 0.5 + size * 0.36,
                overrides,
                Target::Reset,
                Stop::Reset,
                0,
            );
            self.out.height = base_h + fh;
        } else {
            self.out.height = base_h;
        }
        self.out.h_min = plan::global_height(t, own_line, 1) as f32 + extra;
    }

    /// The filter row, its rule, and the session row under it (one line while it fits).
    #[allow(clippy::too_many_arguments)]
    fn filter(
        &mut self,
        m: &mut Measure<'_>,
        input: &Input<'_>,
        filter: &Filter,
        files: u64,
        header: &Header,
        rows: &[Setting],
        overrides: bool,
        pending: Option<u64>,
        status: Option<&str>,
    ) {
        let (_, dv) = self.growth;
        let t = f64::from(self.t);
        // The session row's one-line form: `LABEL: value` pairs, every enum cycling.
        let pairs: Vec<(String, f32, String, Face, Ink, f32, bool)> = rows
            .iter()
            .map(|r| {
                let face = if controls::is_mono(&r.def) { Face::Mono } else { Face::Value };
                let label = format!("{}:", r.def.label);
                let label_w = m.w(&label, Face::Label);
                let marker = r.explicit;
                let marker_w = m.w(" \u{2022}", Face::Value);
                let value_w =
                    controls::reference_texts(&r.def, r.value).iter().map(|s| m.w(s, face)).fold(0.0, f32::max)
                        + marker_w;
                let ink = if r.explicit && !controls::is_unset(r.value) { Ink::Primary } else { Ink::Muted };
                (label, label_w, r.def.display(r.value), face, ink, value_w, marker)
            })
            .collect();
        let header_w = self.header_width(m, header, f32::INFINITY);
        let apply = Actions::measure(m, pending, self.wc);
        let apply_w = apply.as_ref().map(|a| a.width);
        let gap = plan::GAP_WIDE as f32;
        let pair_ws: Vec<f32> = pairs.iter().map(|p| p.1 + PAIR_GAP + p.5).collect();
        let one_line_w = header_w + pair_ws.iter().map(|w| w + gap).sum::<f32>() + apply_w.map_or(0.0, |w| w + gap);
        let one_line = !rows.is_empty()
            && one_line_w <= self.wc
            && !rows.iter().any(|r| matches!(r.def.key, "resize" | "trim_start"));
        let session_budget = if header.name.is_some() { Budget::File } else { Budget::Session };
        let cols = param_columns(m, rows, session_budget, false);
        let measure = self.wc;
        let right = PAD + measure;

        // Row 1: input and chips.
        let base = FILTER_BASE + dv;
        let selected = filter.selected();
        let room = measure - INPUT_MIN - gap;
        // Top chips by count, at most five, as many as fit with the `+N` after them.
        let mut fit = |order: &[usize]| {
            let mut chosen: Vec<(usize, String, f32, bool)> = Vec::new();
            let mut used = 0.0;
            for (k, &i) in order.iter().enumerate() {
                let c = &filter.chips()[i];
                let sel = selected == Some(c.id.as_str());
                let label = format!("{} {}", c.name, format_count_short(c.files));
                let w = m.w(&label, Face::Value);
                let w = if sel { m.bracketed(w, Face::Value) } else { w };
                let remaining = order.len() - k - 1;
                let more_w = if remaining > 0 { CHIP_GAP + m.w(&format!("+{remaining}"), Face::Value) } else { 0.0 };
                let add = if chosen.is_empty() { w } else { CHIP_GAP + w };
                if chosen.len() >= CHIPS_PER_PAGE || used + add + more_w > room {
                    break;
                }
                used += add;
                chosen.push((i, label, w, sel));
            }
            (chosen, used)
        };
        let mut order = filter.page_order(false);
        let (mut chosen, mut used) = fit(&order);
        if selected.is_some() && !chosen.iter().any(|c| c.3) {
            order = filter.page_order(true);
            (chosen, used) = fit(&order);
        }
        let hidden = order.len() - chosen.len();
        self.out.chips_hidden = hidden;
        let more = (hidden > 0).then(|| format!("+{hidden}"));
        let more_w = more.as_ref().map_or(0.0, |s| m.w(s, Face::Value));
        let chips_w = used + more.as_ref().map_or(0.0, |_| if chosen.is_empty() { more_w } else { CHIP_GAP + more_w });
        let mut x = right - chips_w;
        let chips_left = x;
        let size = self.size(Face::Value);
        self.out.chips_shown = chosen.iter().filter(|c| !c.3).count();
        self.out.chip_order = chosen.iter().map(|c| c.0).collect();
        for (i, label, w, sel) in chosen {
            let target = Target::Chip(i);
            let ink = if sel { Ink::Primary } else { Ink::Button { enabled: true } };
            self.push(label, Face::Value, x, base, ink, Role::Plain, Some(target), sel, 2);
            self.out.hits.push((target, text_box(x - CHIP_GAP * 0.5, w + CHIP_GAP, base, size, self.min)));
            x += w + CHIP_GAP;
        }
        if let Some(more) = more {
            self.push(
                more,
                Face::Value,
                x,
                base,
                Ink::Button { enabled: true },
                Role::Plain,
                Some(Target::ChipMore),
                false,
                2,
            );
            self.out.hits.push((Target::ChipMore, text_box(x, more_w, base, size, self.min)));
        }
        let input_right = if chips_w > 0.0 { chips_left - gap } else { right };
        let input_w = (input_right - PAD).max(INPUT_MIN.min(self.wc));
        let placeholder = if filter.query().is_empty() {
            let full = format!(
                "Filter {} types or {} files\u{2026}",
                format_count_grouped(filter.chips().len() as u64),
                format_count_grouped(files)
            );
            if m.w(&full, Face::Value) <= input_w { full } else { "Filter\u{2026}".to_owned() }
        } else {
            filter.query().to_owned()
        };
        let ink = if filter.query().is_empty() { Ink::Muted } else { Ink::Primary };
        self.push(placeholder, Face::Value, PAD, base, ink, Role::Input, Some(Target::Input), false, 1);
        let input_box = text_box(PAD, input_w, base, size, self.min);
        self.out.hits.push((Target::Input, input_box));
        self.out.input = Some((input_box, base));
        // Stops: the input first, then the chips (one stop; ←/→ move between them).
        self.out.stops.insert(0, (Stop::Input, Rect::new(PAD, input_box.y, input_w, input_box.h)));
        if let Some(first) = self.out.hits.iter().find(|h| matches!(h.0, Target::Chip(_))) {
            let r = first.1;
            self.out.stops.insert(1, (Stop::Chips, r));
        }
        let rule_y = FILTER_ROW + dv;
        self.out.rules.push(([PAD, right, rule_y], true));
        let result_h = self.result_row(m, header, rule_y);
        let rule_y = rule_y + result_h;
        if header.name.is_some() {
            self.file_block(m, input, header, cols, overrides, pending, status, rule_y);
            return;
        }

        // Row 2: the session row.
        if one_line {
            let base = rule_y + ONE_LINE_BASE + dv;
            self.header(m, header, base, overrides, f32::INFINITY);
            let mut end = right;
            if let Some(actions) = apply {
                end = right - actions.width - gap;
                self.actions(actions, right, base, 9, true);
            }
            let (gap, offset) = self.spacing(one_line_w, pair_ws.len(), gap);
            let total = pair_ws.iter().sum::<f32>() + gap * pair_ws.len().saturating_sub(1) as f32;
            let mut x = end - offset - total;
            let label_size = self.size(Face::Value);
            for (i, (label, label_w, value, face, ink, _, marker)) in pairs.into_iter().enumerate() {
                let column = (i + 3) as u16;
                if i > 0 {
                    let sx = x - gap * 0.5;
                    let cy = base - 0.36 * label_size;
                    self.out.separators.push([sx, cy - SEPARATOR * 0.5, cy + SEPARATOR * 0.5]);
                }
                self.push(label, Face::Label, x, base, Ink::Primary, Role::Plain, None, false, column);
                self.out.labels.push((i, text_box(x, label_w, base, self.faces.label.size, 0.0)));
                let vx = x + label_w + PAIR_GAP;
                let vw = m.w(&value, face);
                let target = Target::Value(i);
                self.push(value, face, vx, base, ink, Role::Value(i), Some(target), false, column);
                if marker {
                    let mx = vx + vw + m.w(" ", Face::Value);
                    self.push("\u{2022}".into(), Face::Value, mx, base, Ink::Primary, Role::Plain, None, false, column);
                }
                let col_w = pair_ws[i] - label_w - PAIR_GAP;
                let r = text_box(vx, col_w, base, self.size(face), self.min);
                self.out.hits.push((target, r));
                self.out.values.push((i, r, base));
                self.out.stops.push((Stop::Param(i), r));
                x += pair_ws[i] + gap;
            }
            self.out.rung = None;
            self.out.height = plan::filter_height(t, true, 0.0) as f32 + result_h;
            self.out.h_min = self.out.height;
        } else {
            let scope = if header.name.is_some() { plan::Scope::File } else { plan::Scope::Session };
            let (h, h_min) = self.scope_block(m, input, header, scope, cols, overrides, pending, status, rule_y);
            self.out.height = plan::filter_height(t, false, f64::from(h)) as f32 + result_h;
            self.out.h_min = plan::filter_height(t, false, f64::from(h_min)) as f32 + result_h;
        }
    }
}
