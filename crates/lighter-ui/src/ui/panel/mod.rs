//! Configuration controls for the session, selected file, global defaults and filter row.
//! Each `ParamDef` supplies the control type and its pointer and keyboard behavior.
//!
//! The slab owns the presentation (grow or inset, the surface and divider, `Ui::set_compartment`);
//! this module owns what is inside it. Settings are read from the backend only when the scope
//! or [`Backend::settings_generation`] moves, and laid out only when they, the width or the
//! text scale change, so an open compartment costs a frame nothing but its draw.

pub mod controls;
mod documents;
pub use documents::Tool;
mod draw;
mod file;
pub use file::FileTab;
pub mod filter;
mod gif;
pub(super) mod help;
mod icons;
mod layout;
pub(crate) mod resize;

pub use self::draw::DrawFrame;

use lighter_plugin_sdk::ParamValue;
use lighter_plugin_sdk::bytesize::format_count_grouped;

use self::controls::ControlKind;
use self::filter::Filter;
pub use self::layout::Face;
use self::layout::{Header, Input, Layout, What};
use super::results::FileResult;
use super::{CursorShape, Key, Modifiers, PointerKind, ResultAction, TextField, UiAction};
use crate::backend::{
    About, Backend, BackendError, BackendStatus, CodecSummary, FileIndex, FileInfo, GlobalTab, GroupSummary, RunState,
    Scope, Setting, SurfaceKind,
};
use crate::layout::compartment::{Rung, TabsForm};
use crate::layout::{Point, Rect};
use crate::motion::Fade;
use crate::text::TextSystem;
use crate::theme::group_display_name;

/// What `VERSION` reads for 1.2 s after copying.
pub const COPIED: &str = "Copied";
const COPIED_FOR: f64 = 1.2;
/// The `Copied` crossfade.
const COPIED_FADE: f64 = 0.120;

/// About-row items.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AboutItem {
    Formats,
    Version,
    License,
    Notices,
    Settings,
    Releases,
}

/// Keyboard stops inside the compartment, in Tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stop {
    Tool(Tool),
    Resolution(usize),
    /// The filter input (a text field).
    Input,
    /// The type chips (←/→ move between them, Enter/Space toggles).
    Chips,
    /// The global tabs (←/→, `Ctrl+Tab` anywhere in GLOBAL DEFAULTS).
    Tabs,
    Reset,
    CombinePdf,
    Apply,
    Discard,
    /// A parameter, by row index.
    Param(usize),
    CopyError,
    Result(ResultAction),
    ResultMore,
    FileTab(FileTab),
    PlayTrim,
    About(AboutItem),
    /// `+N`: the next rows while the compartment pages.
    More,
}

/// Pointer targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Tool(Tool),
    Resolution(usize),
    Input,
    Chip(usize),
    ChipMore,
    Tab(usize),
    TabMore,
    Reset,
    CombinePdf,
    Apply,
    Discard,
    /// Option `o` of parameter `p`'s strip.
    Option(usize, usize),
    /// Parameter `p`'s value (cycle, scrub, or click to type).
    Value(usize),
    CopyError,
    Result(ResultAction),
    ResultMore,
    FileTab(FileTab),
    PlayTrim,
    Timeline,
    TrimHandle(usize),
    About(AboutItem),
    More,
}

/// What the slab does for the compartment after an input.
#[derive(Clone, Debug, PartialEq)]
pub enum PanelEvent {
    Action(UiAction),
    Result(FileIndex, ResultAction),
    CopyError(String),
    Error(BackendError),
    /// The compartment closed itself (a filter selection left it nothing to show).
    Closed,
}

/// What is open.
#[derive(Clone, Debug, PartialEq)]
enum Mode {
    Closed,
    /// SESSION · … / FILE · …
    Scope,
    /// GLOBAL DEFAULTS.
    Global,
    /// The filter row over the session (or the file it selected).
    Filter,
}

/// Typing into a number or byte size (click to type, Enter commits, Esc cancels).
#[derive(Clone, Debug, PartialEq)]
struct Edit {
    param: usize,
    text: String,
    caret: usize,
    select_all: bool,
}

impl Edit {
    fn clear_selection(&mut self) {
        if self.select_all {
            self.text.clear();
            self.caret = 0;
            self.select_all = false;
        }
    }
}

/// A press inside the compartment.
#[derive(Clone, Copy, Debug)]
struct Press {
    target: Option<Target>,
    at: Point,
    last: Point,
    kind: PointerKind,
    scrubbing: bool,
    /// Steps scrubbed so far (fractional) from `base`.
    steps: f32,
    base: Option<ParamValue>,
}

/// The highlight for the open settings scope.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    /// SESSION · {GROUP}: this group's band stays lit and gets the underline.
    pub group: Option<u8>,
    /// FILE · {name}: this file's tile or square stays lit and gets the frame.
    pub file: Option<FileIndex>,
    /// Multi-selection: these files' tiles or squares stay lit and get frames.
    pub files: Vec<FileIndex>,
    /// A type chip or a type match: its files are lit.
    pub codec: Option<String>,
    /// The rest of the session dims (a selection, not a mere match).
    pub dims: bool,
}

/// The compartment's content.
pub struct Panel {
    mode: Mode,
    /// Session or file scope (SESSION · …, FILE · …, the row under the filter).
    scope: Scope,
    tab: usize,
    tabs: Vec<GlobalTab>,
    filter: Option<Filter>,
    rows: Vec<Setting>,
    read_for: Option<(Option<Scope>, u64, bool)>,
    overrides: bool,
    pending: Option<u64>,
    save_hint: String,
    about: Option<About>,
    pub(crate) formats: Vec<(String, Vec<String>)>,
    header: Header,
    trim: file::Trim,
    resize_source: Option<resize::Source>,
    gif: Option<gif::Playback>,
    documents: documents::Documents,
    editing_range: bool,
    status: Option<String>,
    codecs: Vec<CodecSummary>,
    groups: Vec<GroupSummary>,
    files: u64,
    /// `GPU` and the adapter, or `CPU` (the version line).
    renderer: String,
    layout: Layout,
    layout_key: Option<(u32, u32, u32, bool, u64)>,
    stale: bool,
    rung: Option<Rung>,
    tabs_form: Option<TabsForm>,
    page: usize,
    hover: Option<Target>,
    press: Option<Press>,
    edit: Option<Edit>,
    /// Focused chip while the chips have keyboard focus (index into the shown chips).
    chip_focus: usize,
    copied: Fade,
    copied_until: f64,
    /// When the content last changed (it fades and rises in, columns 24 ms apart).
    shown_at: f64,
    events: Vec<PanelEvent>,
    /// Pointer input changed what is drawn.
    redraw: bool,
}

impl Default for Panel {
    fn default() -> Self {
        Panel::new()
    }
}

/// What a frame's sync reads.
pub struct Sync<'a> {
    pub backend: &'a dyn Backend,
    pub text: &'a mut TextSystem,
    pub width: f32,
    pub t: f32,
    pub touch: bool,
    pub now: f64,
    pub files: u64,
    pub groups: &'a [GroupSummary],
    /// Shown height when the compartment pages, else `None`.
    pub visible_h: Option<f32>,
}

impl Panel {
    pub fn new() -> Panel {
        Panel {
            mode: Mode::Closed,
            scope: Scope::SessionAll,
            tab: 0,
            tabs: Vec::new(),
            filter: None,
            rows: Vec::new(),
            read_for: None,
            overrides: false,
            pending: None,
            save_hint: String::new(),
            about: None,
            formats: Vec::new(),
            header: Header::default(),
            trim: file::Trim::default(),
            resize_source: None,
            gif: None,
            documents: documents::Documents::default(),
            editing_range: false,
            status: None,
            codecs: Vec::new(),
            groups: Vec::new(),
            files: 0,
            renderer: "CPU".to_owned(),
            layout: Layout::default(),
            layout_key: None,
            stale: true,
            rung: None,
            tabs_form: None,
            page: 0,
            hover: None,
            press: None,
            edit: None,
            chip_focus: 0,
            copied: Fade::with_durations(0.0, COPIED_FADE, COPIED_FADE),
            copied_until: f64::NEG_INFINITY,
            shown_at: f64::NEG_INFINITY,
            events: Vec::new(),
            redraw: false,
        }
    }

    // ---------------------------------------------------------------------------------------
    // State

    pub fn is_open(&self) -> bool {
        self.mode != Mode::Closed
    }

    pub fn is_global(&self) -> bool {
        self.mode == Mode::Global
    }

    pub fn filter_open(&self) -> bool {
        self.mode == Mode::Filter
    }

    pub fn filter(&self) -> Option<&Filter> {
        self.filter.as_ref().filter(|_| self.mode == Mode::Filter)
    }

    /// The session or file scope shown (not in GLOBAL DEFAULTS).
    pub fn scope(&self) -> Option<&Scope> {
        matches!(self.mode, Mode::Scope | Mode::Filter).then_some(&self.scope)
    }

    /// The scope values are read from and written to: a tab's in GLOBAL DEFAULTS (`None` for
    /// About), else the session or file scope.
    fn settings_scope(&self) -> Option<Scope> {
        match self.mode {
            Mode::Closed => None,
            Mode::Global => self.tabs.get(self.tab).and_then(|t| t.scope.clone()),
            Mode::Scope | Mode::Filter => Some(self.scope.clone()),
        }
    }

    pub fn set_renderer(&mut self, renderer: String) {
        self.renderer = renderer;
    }

    /// The highlight for the slab.
    pub fn selection(&self) -> Selection {
        match self.mode {
            Mode::Closed | Mode::Global => Selection::default(),
            Mode::Scope | Mode::Filter => {
                let mut s = match &self.scope {
                    Scope::SessionGroup(g) => Selection { group: Some(*g), dims: true, ..Selection::default() },
                    Scope::File(f) => Selection { file: Some(*f), dims: true, ..Selection::default() },
                    Scope::Selection { files, .. } => Selection {
                        file: (files.len() == 1).then(|| files[0]),
                        files: files.clone(),
                        dims: true,
                        ..Selection::default()
                    },
                    Scope::SessionCodec(c) => Selection { codec: Some(c.clone()), dims: true, ..Selection::default() },
                    _ => Selection::default(),
                };
                if let Some(f) = self.filter()
                    && s.file.is_none()
                {
                    if s.codec.is_none() {
                        s.codec = f.lit_codec().map(str::to_owned);
                    }
                    if s.codec.is_none() {
                        s.file = f.current_match();
                    }
                }
                s
            }
        }
    }

    /// The group a codec's files belong to (its mosaic band).
    pub fn codec_group(&self, codec: &str) -> Option<u8> {
        self.codecs.iter().chain(self.filter.iter().flat_map(|f| f.chips())).find(|c| c.id == codec).map(|c| c.group)
    }

    /// Files of `codec` found so far, ascending (kept after the filter closes, so a closing
    /// highlight can fade out).
    pub fn codec_files(&self, codec: &str) -> &[FileIndex] {
        match &self.filter {
            Some(f) if f.members_codec() == Some(codec) => f.members(),
            _ => &[],
        }
    }

    fn changed(&mut self, now: f64) {
        self.documents = documents::Documents::default();
        self.editing_range = false;
        self.formats.clear();
        self.header.more = false;
        self.header.tab = FileTab::Compress;
        self.resize_source = None;
        self.gif = None;
        self.trim.clear();
        self.stale = true;
        self.read_for = None;
        self.page = 0;
        self.edit = None;
        self.press = None;
        self.hover = None;
        self.shown_at = now;
    }

    /// Opens GLOBAL DEFAULTS (the gear, `Ctrl/⌘+,`).
    pub fn open_global(&mut self, now: f64) {
        self.mode = Mode::Global;
        self.changed(now);
    }

    /// Opens a session or file scope (a band, a tile, `Ctrl/⌘+A`).
    pub fn open_scope(&mut self, scope: Scope, now: f64) {
        if self.mode == Mode::Scope && self.scope == scope {
            return;
        }
        self.mode = Mode::Scope;
        self.scope = scope;
        self.changed(now);
    }

    /// Opens the filter row (`Ctrl/⌘+K`, `Ctrl/⌘+F`, the bottom edge); open, it stays.
    pub fn open_filter(&mut self, backend: &dyn Backend, now: f64) {
        if self.mode == Mode::Filter {
            return;
        }
        let mut f = self.filter.take().unwrap_or_default();
        f.set_chips(backend.codecs());
        self.filter = Some(f);
        self.mode = Mode::Filter;
        self.scope = self.filter_scope();
        self.changed(now);
    }

    pub fn close(&mut self) {
        if self.mode == Mode::Closed {
            return;
        }
        self.mode = Mode::Closed;
        self.resize_source = None;
        self.gif = None;
        self.documents = documents::Documents::default();
        self.editing_range = false;
        self.trim.clear();
        self.edit = None;
        self.press = None;
        self.hover = None;
        self.read_for = None;
        if let Some(f) = &mut self.filter {
            f.clear_selection();
        }
    }

    /// The scope under the filter row: the selected chip's, else the whole session.
    fn filter_scope(&self) -> Scope {
        match self.filter.as_ref().and_then(|f| f.selected()) {
            Some(id) => Scope::SessionCodec(id.to_owned()),
            None => Scope::SessionAll,
        }
    }

    /// Esc inside the chain: an edit cancels; a filter selection clears. Returns
    /// false when the compartment itself should close.
    pub fn escape(&mut self, now: f64) -> bool {
        if self.header.more {
            self.set_more(false);
            return true;
        }
        if self.edit.take().is_some() {
            self.stale = true;
            self.redraw = true;
            return true;
        }
        if self.mode == Mode::Filter && self.scope != Scope::SessionAll {
            if let Some(f) = &mut self.filter {
                f.clear_selection();
            }
            self.scope = Scope::SessionAll;
            self.changed(now);
            return true;
        }
        false
    }

    pub(super) fn rerun_label(&self) -> Option<&'static str> {
        self.header.rerun_label
    }
    pub(super) fn save_blocked(&self) -> bool {
        self.is_open() && self.header.plan.blocked
    }

    pub(super) fn apply_label(&self) -> &str {
        self.header.pending_action.as_deref().unwrap_or("Apply")
    }

    /// The file of the latest [`Submission::Bytes`] or hovered tile isn't tracked here;
    /// this checks whether a scope header or multi-file group bar wants updates.
    fn selection_groups(&self, backend: &dyn Backend, files: &[FileIndex]) -> Vec<u8> {
        let mut groups: Vec<u8> = files.iter().filter_map(|&i| backend.file(i).map(|f| f.group)).collect();
        groups.sort_unstable();
        groups.dedup();
        groups
    }

    /// A file can finish, fail or be undone while its settings are open.
    pub(super) fn file_updated(&mut self, i: FileIndex) {
        let relevant = match self.scope() {
            Some(Scope::File(f)) => *f == i,
            Some(Scope::Selection { files, .. }) => files.contains(&i),
            _ => false,
        };
        if relevant {
            self.read_for = None;
            self.gif = None;
        }
    }

    pub(super) fn saved_count(&self) -> usize {
        self.header.saved_count
    }

    pub(super) fn result(&self) -> Option<&FileResult> {
        if !matches!(self.scope(), Some(Scope::File(_))) {
            return None;
        }
        self.header.result.as_ref()
    }

    pub(super) fn original(&self) -> Option<&FileResult> {
        if !matches!(self.scope(), Some(Scope::File(_))) {
            return None;
        }
        self.header.original.as_ref()
    }

    pub fn error_text(&self) -> Option<&str> {
        match self.scope() {
            Some(Scope::File(_)) => self.header.visible_error(),
            _ => None,
        }
    }

    /// Bounds of the visible error summary, relative to the compartment divider.
    pub fn error_rect(&self) -> Option<Rect> {
        self.target_rect(Target::CopyError)
    }

    /// The session's groups or codecs changed.
    pub fn groups_changed(&mut self, backend: &dyn Backend) {
        self.codecs = backend.codecs();
        if let Some(f) = &mut self.filter {
            f.set_chips(self.codecs.clone());
            if self.mode == Mode::Filter && matches!(self.scope, Scope::SessionCodec(_)) && f.selected().is_none() {
                self.scope = Scope::SessionAll;
            }
        }
        self.read_for = None;
    }

    /// The session was cleared: nothing is left to select.
    pub fn session_cleared(&mut self) {
        if matches!(self.mode, Mode::Scope | Mode::Filter) {
            self.close();
            self.events.push(PanelEvent::Closed);
        }
        if let Some(f) = &mut self.filter {
            f.restart_scans();
            f.set_chips(Vec::new());
        }
        self.codecs.clear();
    }

    pub fn take_events(&mut self) -> Vec<PanelEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.redraw)
    }

    // ---------------------------------------------------------------------------------------
    // Frame

    /// Reads what moved, scans the filter, lays out. Returns `(H_c, h_min)` while open.
    pub fn sync(&mut self, s: Sync<'_>) -> Option<(f32, f32)> {
        if self.mode == Mode::Closed {
            return None;
        }
        self.files = s.files;
        if self.groups.as_slice() != s.groups {
            self.groups = s.groups.to_vec();
            self.read_for = None;
        }
        if s.now >= self.copied_until && self.copied.target() > 0.0 {
            self.copied.set(0.0, s.now, false);
        }
        let files = u32::try_from(s.files).unwrap_or(u32::MAX);
        if let Some(f) = self.filter.as_mut().filter(|_| self.mode == Mode::Filter)
            && f.scanning(files)
            && f.scan(s.backend, files)
        {
            self.redraw = true;
        }
        self.read(s.backend);
        let key = (s.width.to_bits(), s.t.to_bits(), s.visible_h.unwrap_or(-1.0).to_bits(), s.touch, s.files);
        if self.stale || self.layout_key != Some(key) {
            self.relayout(s.text, s.width, s.t, s.touch, s.visible_h);
            self.layout_key = Some(key);
            self.stale = false;
        }
        Some((self.layout.height, self.layout.h_min))
    }

    /// More filter scanning remains.
    pub fn scanning(&self) -> bool {
        let files = u32::try_from(self.files).unwrap_or(u32::MAX);
        self.filter().is_some_and(|f| f.scanning(files))
    }

    fn read(&mut self, backend: &dyn Backend) {
        let generation = backend.settings_generation();
        let about_tab = self.mode == Mode::Global;
        if self.mode == Mode::Global
            && (self.tabs.is_empty() || self.read_for.as_ref().is_none_or(|r| r.1 != generation))
        {
            let tabs = backend.global_tabs();
            if tabs != self.tabs {
                self.tabs = tabs;
                self.tab = self.tab.min(self.tabs.len().saturating_sub(1));
            }
        }
        let scope = self.settings_scope();
        if let Some(Scope::File(i)) = scope
            && self.header.file.as_ref().and_then(|f| f.state) != backend.run_state(Some(i))
        {
            // A queued run must not keep showing the previous result as current.
            self.read_for = None;
        }
        let key = (scope.clone(), generation, about_tab);
        if self.read_for.as_ref() == Some(&key) {
            return;
        }
        self.read_for = Some(key);
        self.stale = true;
        self.rows = scope.as_ref().map(|s| backend.settings(s)).unwrap_or_default();
        self.overrides = scope.as_ref().is_some_and(|s| backend.has_overrides(s));
        self.pending = scope.as_ref().filter(|s| backend.has_pending_changes(s)).map(|s| backend.pending_apply(s));
        let on_about = self.mode == Mode::Global && self.tabs.get(self.tab).is_some_and(|t| t.scope.is_none());
        self.about = on_about.then(|| backend.about());
        self.header = self.header_for(backend);
        if matches!(scope, Some(Scope::File(_) | Scope::Selection { .. })) {
            self.header.copy_only |= controls::fixed_copy(&self.rows, self.header.svg());
            self.header.output_folder = backend
                .settings(&Scope::Output)
                .into_iter()
                .find(|r| r.def.key == "folder" && r.explicit)
                .and_then(|r| r.display_override);
        }
        let loaded = !self.tabs.is_empty() || !backend.global_tabs().is_empty();
        self.status = (self.rows.is_empty() && !on_about).then(|| {
            if backend.status() == BackendStatus::NotConnected {
                "Engine not connected".to_owned()
            } else if !loaded {
                "Loading settings\u{2026}".to_owned()
            } else if matches!(self.scope, Scope::File(_)) && self.mode != Mode::Global {
                "No settings for this file".to_owned()
            } else {
                "No settings here".to_owned()
            }
        });
        if let Some(e) = &self.edit
            && e.param >= self.rows.len()
        {
            self.edit = None;
        }
    }

    fn header_for(&self, backend: &dyn Backend) -> Header {
        let session = |name: String, count: u64| Header {
            title: format!("SESSION \u{b7} {name} ({})", format_count_grouped(count)),
            name: None,
            button: "Reset",
            error: None,
            result: None,
            original: None,
            ..Header::default()
        };
        let active_scope = match self.settings_scope() {
            Some(scope) => scope,
            None => return Header::default(),
        };
        let pending_tabs_for = |scope: &Scope| -> [bool; 6] {
            let mut flags = [false; 6];
            for row in &self.rows {
                if backend.is_key_pending(scope, row.def.key)
                    && let Some(tab) = FileTab::for_key(row.def.key)
                {
                    flags[tab as usize] = true;
                }
            }
            flags
        };
        match &active_scope {
            Scope::SessionAll => session("ALL".into(), self.files),
            Scope::SessionGroup(g) => {
                let summary = self.groups.iter().find(|s| s.group == *g);
                let name = summary.map_or_else(|| group_display_name(*g).to_owned(), |s| s.name.clone());
                session(name, summary.map_or(0, |s| s.files))
            }
            Scope::SessionCodec(id) => {
                let codec = self.codecs.iter().find(|c| &c.id == id);
                session(codec.map_or_else(|| id.clone(), |c| c.name.clone()), codec.map_or(0, |c| c.files))
            }
            Scope::File(i) => {
                let info = backend.file(*i);
                let result = info.as_ref().and_then(|f| FileResult::read(backend, *i, f));
                let original = info.as_ref().and_then(|f| FileResult::source(backend, *i, f, result.as_ref()));
                let state = backend.run_state(Some(*i));
                let mut rerun_label = file_rerun_label(state, info.as_ref());
                let mut pending_tabs = pending_tabs_for(&active_scope);
                let plan = backend.document_plan(*i);
                let document_pending = backend.document_pending(*i);
                if document_pending {
                    pending_tabs[FileTab::Pages as usize] = plan.as_ref().is_some_and(|p| {
                        p.mode != crate::engine::documents::PageMode::Extract
                            || p.sources.iter().any(|s| !s.pages.is_empty())
                    });
                    pending_tabs[FileTab::Convert as usize] = plan.as_ref().is_none_or(|p| p.format != "pdf");
                }
                let pending_here =
                    document_pending || pending_tabs.contains(&true) || backend.is_key_pending(&active_scope, "output");
                let copy_only = backend.is_result_input(*i);
                let overwrite = !copy_only
                    && plan.is_none()
                    && self.rows.iter().any(|r| r.def.key == "output" && r.value == ParamValue::Enum(1));
                if rerun_label == Some("Run again") && result.as_ref().is_some_and(|r| !r.original) {
                    rerun_label = Some(if overwrite { "Replace original" } else { "Save another" });
                }
                let pending_action = if self.pending == Some(1) && pending_here && state != Some(RunState::Paused) {
                    self.save_label(
                        backend,
                        &active_scope,
                        plan.as_ref(),
                        overwrite,
                        pending_tabs[FileTab::Resize as usize],
                    )
                } else {
                    None
                };
                Header {
                    file: info.as_ref().map(|f| layout::FileSummary {
                        kind: f.kind,
                        name: f.name.clone(),
                        bytes_in: f.bytes_in,
                        bytes_out: f.bytes_out,
                        state,
                        original_size: self.resize_source.as_ref().and_then(|p| p.probe.size),
                        saved_size: backend.output_dimensions(*i),
                    }),
                    more: self.header.more && (result.is_some() || original.is_some()),
                    tab: self.header.tab.valid(&self.rows, info.as_ref().map(|f| f.name.as_str()), true),
                    duration: self.trim.duration(),
                    plan: file::PlanView::default(),
                    has_document_plan: plan.is_some(),
                    copy_only,
                    saved_count: result.as_ref().filter(|r| !r.original && original.is_some()).map_or(0, |r| r.count),
                    saved_sources: Vec::new(),
                    output_folder: None,
                    document_error: None,
                    title: "FILE \u{b7} ".into(),
                    name: Some(info.as_ref().map_or_else(|| format!("File {}", i + 1), |f| f.name.clone())),
                    button: "Inherit",
                    result,
                    original,
                    error: info.and_then(|f| f.error),
                    categorized: true,
                    allow_file_tabs: true,
                    is_global: false,
                    rerun_label,
                    can_combine_pdf: false,
                    pending_tabs,
                    pending_here,
                    pending_action,
                    group_tabs: Vec::new(),
                    group_tab: 0,
                }
            }
            Scope::Selection { files, group } => {
                let distinct_groups = self.selection_groups(backend, files);
                let selection_pending = |g: Option<u8>| {
                    let scope = Scope::Selection { files: files.clone(), group: g };
                    backend.settings(&scope).iter().any(|r| backend.is_key_pending(&scope, r.def.key))
                };
                let (group_tabs, group_tab) = if distinct_groups.len() >= 2 {
                    let mut tabs = Vec::with_capacity(distinct_groups.len() + 1);
                    tabs.push(("All".to_owned(), selection_pending(None)));
                    for &g in &distinct_groups {
                        tabs.push((group_display_name(g).to_owned(), selection_pending(Some(g))));
                    }
                    let selected_tab =
                        group.and_then(|g| distinct_groups.iter().position(|&dg| dg == g).map(|i| i + 1)).unwrap_or(0);
                    (tabs, selected_tab)
                } else {
                    (Vec::new(), 0)
                };
                let mut image_count = 0;
                let mut saved_sources = Vec::new();
                let mut saved_count = 0;
                for &i in files {
                    let Some(file) = backend.file(i) else { continue };
                    image_count += usize::from(file.kind == SurfaceKind::Image);
                    if group.is_some_and(|g| file.group != g) || file.bytes_out.is_none() {
                        continue;
                    }
                    let n = backend.output_count(i);
                    if n > 0 && backend.source_path(i).is_some() {
                        saved_sources.push(i);
                        saved_count += n;
                    }
                }
                let can_combine_pdf = image_count >= 2 && (*group == Some(0) || image_count == files.len());
                let rerun_label = selection_rerun_label(backend, files);
                let pending_tabs = pending_tabs_for(&active_scope);
                let title = match (distinct_groups.as_slice(), *group) {
                    ([g], _) => format!(
                        "SELECTED \u{b7} {} ({})",
                        group_display_name(*g),
                        format_count_grouped(files.len() as u64)
                    ),
                    (_, Some(g)) => {
                        let count =
                            files.iter().filter(|&&i| backend.file(i).is_some_and(|f| f.group == g)).count() as u64;
                        format!("SELECTED \u{b7} {} ({})", group_display_name(g), format_count_grouped(count))
                    }
                    _ => format!("SELECTED \u{b7} ALL ({})", format_count_grouped(files.len() as u64)),
                };
                Header {
                    tab: self.header.tab.valid(&self.rows, None, false),
                    title,
                    button: "Reset",
                    categorized: true,
                    allow_file_tabs: false,
                    is_global: false,
                    rerun_label,
                    can_combine_pdf,
                    saved_sources,
                    saved_count,
                    copy_only: files.iter().all(|&i| backend.is_result_input(i)),
                    pending_tabs,
                    group_tabs,
                    group_tab,
                    ..Header::default()
                }
            }
            Scope::Global { group: Some(_) } => Header {
                categorized: true,
                allow_file_tabs: false,
                is_global: true,
                tab: self.header.tab.valid(&self.rows, None, false),
                button: "Reset",
                ..Header::default()
            },
            Scope::Global { group: None } | Scope::Output | Scope::Shell | Scope::Performance => {
                Header { is_global: true, button: "Reset", ..Header::default() }
            }
        }
    }

    fn save_label(
        &self,
        backend: &dyn Backend,
        scope: &Scope,
        plan: Option<&crate::engine::documents::DocumentPlan>,
        overwrite: bool,
        resizing: bool,
    ) -> Option<String> {
        if let Some(plan) = plan {
            return Some(format!("Save {}", crate::engine::documents::format_label(plan.format)));
        }
        if overwrite {
            return Some("Replace original".into());
        }
        for r in &self.rows {
            if controls::is_destination(r.def.key, r.value) && backend.is_key_pending(scope, r.def.key) {
                return Some(format!("Save {}", controls::row_display(r)));
            }
        }
        let resized = resizing && self.rows.iter().any(|r| r.def.key == "resize" && r.value != ParamValue::Enum(0));
        resized.then(|| "Resize".to_owned())
    }

    fn relayout(&mut self, text: &mut TextSystem, width: f32, t: f32, touch: bool, visible_h: Option<f32>) {
        self.header.document_error = None;
        if self.header.document_tab() || self.header.has_document_plan {
            self.header.document_error.clone_from(&self.documents.error);
        }
        let labels: Vec<String> = self.tabs.iter().map(|t| t.label.clone()).collect();
        let status = self.status.as_deref();
        // Preview dimensions, DPI, trim and size targets without changing the draft.
        let mut rows = std::borrow::Cow::Borrowed(self.rows.as_slice());
        let mut invalid = None;
        if let Some(e) = &self.edit
            && let Some(row) = self.rows.get(e.param)
            && self.is_scalar(e.param)
            && e.text != controls::row_edit_text(row)
        {
            let preview = &mut rows.to_mut()[e.param];
            match controls::parse_scalar(row, &controls::input_text(row, &e.text)) {
                Ok(v) => {
                    preview.value = v;
                    preview.mixed = false;
                }
                Err(message) => {
                    preview.mixed = true;
                    invalid = Some(message);
                }
            }
        }
        let mut plan = self.documents.describe(self.header.tab, self.editing_range, &rows, self.header.document_tab());
        plan.copy |= self.header.copy_only;
        plan.check_media(&self.header, &rows);
        self.header.plan = plan;
        self.save_hint = invalid.unwrap_or_else(|| self.describe_save(&rows));
        let what = match self.mode {
            Mode::Global => What::Global {
                tabs: &labels,
                tab: self.tab,
                header: &self.header,
                rows: &rows,
                overrides: self.overrides,
                about: self.about.as_ref(),
                formats: &self.formats,
                status: if self.tabs.is_empty() { status.or(Some("Loading settings\u{2026}")) } else { status },
            },
            Mode::Filter => match &self.filter {
                Some(filter) => What::Filter {
                    filter,
                    files: self.files,
                    header: &self.header,
                    rows: &rows,
                    overrides: self.overrides,
                    pending: self.pending(),
                    status,
                },
                None => return,
            },
            Mode::Scope => What::Scope {
                header: &self.header,
                rows: &rows,
                overrides: self.overrides,
                pending: self.pending(),
                status,
            },
            Mode::Closed => return,
        };
        let input =
            Input { width, t, touch, visible_h, what, rung: self.rung, tabs_form: self.tabs_form, page: self.page };
        self.layout = layout::layout(text, input);
        self.rung = self.layout.rung;
        self.tabs_form = self.layout.tabs_form;
        self.chip_focus = self.chip_focus.min(self.layout.chip_order.len().saturating_sub(1));
    }

    pub fn needs_frame(&self, now: f64) -> bool {
        let fading = now < self.shown_at + draw::CONTENT_IN;
        self.is_open() && (fading || self.copied.is_animating(now) || self.scanning() || self.playing_trim())
    }

    pub fn next_wake(&self) -> Option<f64> {
        let copied = (self.is_open() && self.copied.target() > 0.0).then_some(self.copied_until);
        copied.into_iter().chain(self.gif.as_ref().and_then(|g| g.next)).min_by(f64::total_cmp)
    }

    // ---------------------------------------------------------------------------------------
    // Keyboard

    /// Focus stops in Tab order.
    pub fn stops(&self) -> Vec<Stop> {
        if !self.is_open() {
            return Vec::new();
        }
        self.layout
            .stops
            .iter()
            .map(|s| s.0)
            .filter(|stop| match stop {
                _ if self.header.more => matches!(stop, Stop::Result(_) | Stop::ResultMore),
                Stop::Param(p) => self.available(*p),
                _ => true,
            })
            .collect()
    }

    /// The focus rect of `stop`, relative to the compartment top.
    pub fn stop_rect(&self, stop: Stop) -> Option<Rect> {
        self.layout.stops.iter().find(|s| s.0 == stop).map(|s| s.1)
    }

    /// The text field for IME and the touch keyboard: the edit or the filter input.
    pub fn text_field(&self, focus: Option<Stop>, top: f32) -> Option<TextField> {
        if self.editing_range && focus == Some(Stop::Tool(Tool::Range)) {
            let r = self.stop_rect(Stop::Tool(Tool::Range))?;
            return Some(TextField { caret: Rect::new(r.right(), top + r.y, 1., r.h), numeric: false });
        }
        if let Some(e) = &self.edit {
            let (_, r, _) = self.layout.values.iter().find(|v| v.0 == e.param)?;
            let numeric = !self.rows.get(e.param).is_some_and(|r| matches!(r.def.key, "suffix" | "folder"));
            return Some(TextField { caret: Rect::new(r.x, top + r.y, 1.0, r.h), numeric });
        }
        if focus == Some(Stop::Input) && self.mode == Mode::Filter {
            let (r, _) = self.layout.input?;
            return Some(TextField { caret: Rect::new(r.x, top + r.y, 1.0, r.h), numeric: false });
        }
        None
    }

    /// Typing reaches the edit, or the filter input when it has focus.
    pub fn text_input(&mut self, text: &str, focus: Option<Stop>) {
        if self.editing_range && focus == Some(Stop::Tool(Tool::Range)) {
            self.range_input(text);
            return;
        }
        if let Some(e) = &mut self.edit {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if clean.is_empty() {
                return;
            }
            e.clear_selection();
            e.text.insert_str(e.caret, &clean);
            e.caret += clean.len();
            self.stale = true;
            self.redraw = true;
        } else if focus == Some(Stop::Input)
            && let Some(f) = self.filter.as_mut().filter(|_| self.mode == Mode::Filter)
        {
            f.insert(text);
            self.stale = true;
            self.redraw = true;
        }
    }

    /// A key while the compartment is open. `focus` is the focused stop, if any. Returns true
    /// when handled.
    pub fn key(&mut self, key: Key, mods: Modifiers, focus: Option<Stop>, backend: &mut dyn Backend, now: f64) -> bool {
        if self.editing_range && focus == Some(Stop::Tool(Tool::Range)) {
            return self.range_key(key, mods);
        }
        if !self.is_open() {
            return false;
        }
        if self.edit.is_some() {
            return self.edit_key(key, mods, backend);
        }
        if key == Key::Tab && mods.ctrl && self.mode == Mode::Global && !self.tabs.is_empty() {
            let n = self.tabs.len();
            let next = if mods.shift { (self.tab + n - 1) % n } else { (self.tab + 1) % n };
            self.select_tab(next, now);
            return true;
        }
        if key == Key::Tab && mods.ctrl && self.header.categorized && self.mode == Mode::Scope {
            self.cycle_file_tab(if mods.shift { -1 } else { 1 }, now);
            return true;
        }
        let held = mods.alt || mods.ctrl || mods.logo;
        if held {
            return false;
        }
        let Some(stop) = focus else { return false };
        let dir = match key {
            Key::Left | Key::Down => -1,
            Key::Right | Key::Up => 1,
            _ => 0,
        };
        match stop {
            Stop::Input => self.input_key(key, now),
            Stop::Chips => match key {
                Key::Left | Key::Right => {
                    let n = self.layout.chip_order.len();
                    if n > 0 {
                        self.chip_focus = (self.chip_focus as i64 + i64::from(dir)).rem_euclid(n as i64) as usize;
                        self.redraw = true;
                    }
                    true
                }
                Key::Enter | Key::Space => {
                    if let Some(&i) = self.layout.chip_order.get(self.chip_focus) {
                        self.activate(Target::Chip(i), backend, now);
                    }
                    true
                }
                _ => false,
            },
            Stop::Tabs => match key {
                Key::Left | Key::Right if !self.tabs.is_empty() => {
                    let n = self.tabs.len() as i64;
                    self.select_tab((self.tab as i64 + i64::from(dir)).rem_euclid(n) as usize, now);
                    true
                }
                _ => false,
            },
            Stop::Param(p) => match key {
                Key::Backspace | Key::Delete if self.rows.get(p).is_some_and(|r| r.def.key == "folder") => {
                    if let Some(scope) = self.settings_scope() {
                        match backend.set_text(scope, "folder", "") {
                            Ok(_) => {
                                self.read_for = None;
                                self.stale = true;
                                self.redraw = true;
                            }
                            Err(err) => self.events.push(PanelEvent::Error(err)),
                        }
                    }
                    true
                }
                Key::Left | Key::Right | Key::Up | Key::Down => {
                    let steps = if mods.shift && self.is_scalar(p) { dir * 10 } else { dir };
                    self.step_param(p, steps, backend);
                    true
                }
                Key::Enter | Key::Space => {
                    self.activate(Target::Value(p), backend, now);
                    true
                }
                _ => false,
            },
            Stop::Reset => self.press_key(key, Target::Reset, backend, now),
            Stop::CombinePdf => self.press_key(key, Target::CombinePdf, backend, now),
            Stop::Apply => self.press_key(key, Target::Apply, backend, now),
            Stop::Discard => self.press_key(key, Target::Discard, backend, now),
            Stop::About(item) => self.press_key(key, Target::About(item), backend, now),
            Stop::Tool(tool) => self.press_key(key, Target::Tool(tool), backend, now),
            Stop::Resolution(i) => self.press_key(key, Target::Resolution(i), backend, now),
            Stop::Result(action) => self.press_key(key, Target::Result(action), backend, now),
            Stop::ResultMore => self.press_key(key, Target::ResultMore, backend, now),
            Stop::FileTab(tab) => self.press_key(key, Target::FileTab(tab), backend, now),
            Stop::PlayTrim => self.press_key(key, Target::PlayTrim, backend, now),
            Stop::CopyError => self.press_key(key, Target::CopyError, backend, now),
            Stop::More => self.press_key(key, Target::More, backend, now),
        }
    }

    fn press_key(&mut self, key: Key, target: Target, backend: &mut dyn Backend, now: f64) -> bool {
        if matches!(key, Key::Enter | Key::Space) {
            self.activate(target, backend, now);
            true
        } else {
            false
        }
    }

    fn input_key(&mut self, key: Key, now: f64) -> bool {
        let Some(f) = self.filter.as_mut() else { return false };
        let handled = match key {
            Key::Backspace => f.backspace(),
            Key::Delete => f.delete(),
            Key::Left => f.move_caret(-1),
            Key::Right => f.move_caret(1),
            Key::Home => {
                f.caret_to(false);
                true
            }
            Key::End => {
                f.caret_to(true);
                true
            }
            Key::Up | Key::Down => {
                f.cycle(if key == Key::Up { -1 } else { 1 });
                true
            }
            Key::Enter => {
                if let Some(c) = f.type_match().map(|c| c.id.clone()) {
                    if f.selected() != Some(c.as_str()) {
                        f.toggle_chip(&c);
                    }
                    self.scope = Scope::SessionCodec(c);
                    self.changed(now);
                } else if let Some(file) = f.current_match() {
                    self.scope = Scope::File(file);
                    self.changed(now);
                }
                true
            }
            _ => return false,
        };
        self.stale = true;
        self.redraw = true;
        handled || matches!(key, Key::Backspace | Key::Delete | Key::Left | Key::Right)
    }

    fn edit_key(&mut self, key: Key, mods: Modifiers, backend: &mut dyn Backend) -> bool {
        let Some(e) = self.edit.as_mut() else { return false };
        match key {
            Key::Char('a' | 'A') if mods.command() => {
                e.caret = e.text.len();
                e.select_all = true;
                self.redraw = true;
                return true;
            }
            Key::Backspace | Key::Delete if e.select_all => e.clear_selection(),
            Key::Left if e.select_all => e.caret = 0,
            Key::Backspace => {
                if let Some((i, _)) = e.text[..e.caret].char_indices().next_back() {
                    e.text.replace_range(i..e.caret, "");
                    e.caret = i;
                }
            }
            Key::Delete => {
                if let Some(c) = e.text[e.caret..].chars().next() {
                    e.text.replace_range(e.caret..e.caret + c.len_utf8(), "");
                }
            }
            Key::Left => {
                if let Some((i, _)) = e.text[..e.caret].char_indices().next_back() {
                    e.caret = i;
                }
            }
            Key::Right => {
                if let Some(c) = e.text[e.caret..].chars().next() {
                    e.caret += c.len_utf8();
                }
            }
            Key::Home => e.caret = 0,
            Key::End => e.caret = e.text.len(),
            Key::Enter | Key::Tab => {
                self.commit_edit(backend);
                // Tab continues to the next stop (the slab moves focus).
                return key == Key::Enter || self.edit.is_some();
            }
            Key::Escape => self.edit = None,
            _ => return false,
        }
        if let Some(e) = &mut self.edit {
            e.select_all = false;
        }
        self.stale = true;
        self.redraw = true;
        true
    }

    /// Freeze a typed value into the draft before changing compartments. Invalid
    /// input stays visible for correction or an explicit Escape.
    pub fn finish_edit(&mut self, backend: &mut dyn Backend) -> bool {
        self.commit_edit(backend);
        self.edit.is_none()
    }

    fn commit_edit(&mut self, backend: &mut dyn Backend) {
        let Some(e) = self.edit.take() else { return };
        self.stale = true;
        let Some(scope) = self.settings_scope() else { return };
        let Some(row) = self.rows.get(e.param) else { return };
        let key = row.def.key;
        if e.text == controls::row_edit_text(row) {
            return;
        }
        let text = controls::input_text(row, &e.text);
        if self.is_scalar(e.param)
            && let Err(message) = controls::parse_scalar(row, &text)
        {
            self.edit = Some(e);
            self.events.push(PanelEvent::Error(BackendError::Rejected(message)));
            return;
        }
        match backend.set_text(scope.clone(), key, &text) {
            Ok(v) => {
                self.local_value(e.param, v, &scope);
                if matches!(key, "suffix" | "folder") {
                    self.read_for = None;
                }
            }
            Err(err) => {
                // Keep the field open with what was typed, so it can be corrected.
                self.edit = Some(Edit { param: e.param, caret: text.len(), text, select_all: false });
                self.events.push(PanelEvent::Error(err));
            }
        }
        self.redraw = true;
    }

    fn is_scalar(&self, p: usize) -> bool {
        self.rows.get(p).is_some_and(|r| {
            controls::control_kind(&r.def) == ControlKind::Scalar && !matches!(r.def.key, "suffix" | "folder")
        })
    }

    pub(in crate::ui) fn selected_option(&self, p: usize) -> Option<usize> {
        controls::destination_selection(&self.rows[p], self.header.svg())
    }

    fn step_param(&mut self, p: usize, steps: i32, backend: &mut dyn Backend) {
        let Some(row) = self.rows.get(p) else { return };
        let next = if self.header.svg() && row.def.key == "format" {
            let options = controls::SVG_FORMATS;
            let pos = options.iter().position(|&o| Some(o) == self.selected_option(p)).unwrap_or_default();
            let next = (pos as i32 + steps).rem_euclid(options.len() as i32);
            ParamValue::Enum(options[next as usize] as u16)
        } else {
            controls::step(&row.def, row.value, steps)
        };
        self.set_value(p, next, backend);
    }

    /// AccessKit `Increment` / `Decrement` on a parameter.
    pub fn step_value(&mut self, p: usize, delta: i32, backend: &mut dyn Backend) {
        self.step_param(p, delta, backend);
        self.redraw = true;
    }

    /// AccessKit `SetValue` on a parameter: the text goes through its parser like typing
    /// (`500k`, `1.5 MB`, `off`); a value it rejects stays in the field with the notice.
    pub fn set_value_text(&mut self, p: usize, text: &str, backend: &mut dyn Backend) {
        if !self.available(p) {
            return;
        }
        self.edit = Some(Edit { param: p, text: text.to_owned(), caret: text.len(), select_all: false });
        self.commit_edit(backend);
    }

    fn set_value(&mut self, p: usize, value: ParamValue, backend: &mut dyn Backend) {
        let Some(scope) = self.settings_scope() else { return };
        let Some(row) = self.rows.get(p) else { return };
        if !self.available(p) || (row.value == value && !row.mixed && (!scope.is_global() || row.explicit)) {
            return;
        }
        let export =
            controls::is_destination(row.def.key, value) && matches!(scope, Scope::File(_) | Scope::Selection { .. });
        match backend.set_override(scope.clone(), row.def.key, value) {
            Ok(()) => {
                self.local_value(p, value, &scope);
                // A new destination needs its own explicit overwrite choice.
                if export && let Some(output) = self.rows.iter().position(|r| r.def.key == "output") {
                    self.set_value(output, ParamValue::Enum(0), backend);
                }
            }
            Err(err) => self.events.push(PanelEvent::Error(err)),
        }
    }

    /// Shows a written value at once (the engine's generation follows).
    fn local_value(&mut self, p: usize, value: ParamValue, scope: &Scope) {
        if let Some(row) = self.rows.get_mut(p) {
            row.value = value;
            row.explicit = true;
            row.mixed = false;
            let _ = scope;
            self.overrides = true;
        }
        self.stale = true;
        self.redraw = true;
    }

    fn select_tab(&mut self, tab: usize, now: f64) {
        if tab != self.tab && tab < self.tabs.len() {
            self.tab = tab;
            self.changed(now);
            self.redraw = true;
        }
    }

    /// What activating a target does (click, Enter, Space, AccessKit `Click`).
    pub fn activate(&mut self, target: Target, backend: &mut dyn Backend, now: f64) {
        if self.header.more && target != Target::ResultMore {
            self.set_more(false);
        }
        match target {
            Target::ResultMore => self.set_more(!self.header.more),
            Target::Tool(tool) => self.activate_tool(tool),
            Target::Resolution(i) => self.choose_resolution(i, backend),
            Target::FileTab(tab) => self.select_file_tab(tab, now),
            Target::PlayTrim => self.toggle_play(now),
            Target::Timeline | Target::TrimHandle(_) => {}
            Target::Input => {}
            Target::Chip(i) => {
                let Some(f) = self.filter.as_mut() else { return };
                let Some(id) = f.chips().get(i).map(|c| c.id.clone()) else { return };
                f.toggle_chip(&id);
                self.scope = self.filter_scope();
                self.changed(now);
            }
            Target::ChipMore => {
                if let Some(f) = self.filter.as_mut() {
                    f.next_page(self.layout.chips_shown);
                    self.stale = true;
                }
            }
            Target::Tab(i) => {
                if self.mode == Mode::Global {
                    self.select_tab(i, now);
                } else if let Scope::Selection { files, .. } = &self.scope {
                    let distinct_groups = self.selection_groups(backend, files);
                    if distinct_groups.len() >= 2 && i <= distinct_groups.len() {
                        let group = if i == 0 { None } else { Some(distinct_groups[i - 1]) };
                        self.scope = Scope::Selection { files: files.clone(), group };
                        self.changed(now);
                    }
                }
            }
            Target::TabMore => {
                if let Some(t) = self.layout.next_hidden_tab {
                    self.select_tab(t, now);
                }
            }
            Target::Reset => {
                let Some(scope) = self.settings_scope() else { return };
                if !self.overrides {
                    return;
                }
                match backend.reset(scope) {
                    Ok(()) => {
                        self.overrides = false;
                        self.documents = documents::Documents::default();
                        self.read_for = None;
                    }
                    Err(err) => self.events.push(PanelEvent::Error(err)),
                }
            }
            Target::CombinePdf => {
                if let Scope::Selection { files, .. } = &self.scope {
                    let paths: Vec<_> = files
                        .iter()
                        .filter_map(|&i| {
                            let info = backend.file(i)?;
                            (info.kind == SurfaceKind::Image).then_some(info.path).flatten()
                        })
                        .collect();
                    if paths.len() >= 2 {
                        self.events.push(PanelEvent::Action(UiAction::CombineImagesToPdf(paths)));
                    }
                }
            }
            Target::Apply | Target::Discard => {
                if target == Target::Apply && self.header.plan.blocked {
                    return;
                }
                let Some(scope) = self.settings_scope().filter(|s| !s.is_global()) else { return };
                if target == Target::Apply && self.pending().is_none() {
                    let targets = match &scope {
                        Scope::File(i) => vec![*i],
                        Scope::Selection { files, .. } => files.clone(),
                        _ => Vec::new(),
                    };
                    if !targets.is_empty() {
                        match backend.rerun(&targets) {
                            Ok(()) => self.read_for = None,
                            Err(err) => self.events.push(PanelEvent::Error(err)),
                        }
                    }
                    self.redraw = true;
                    return;
                }
                let result = if target == Target::Apply {
                    if !self.finish_edit(backend) {
                        return;
                    }
                    backend.apply(scope)
                } else {
                    self.edit = None;
                    self.documents = documents::Documents::default();
                    backend.discard(scope)
                };
                match result {
                    Ok(()) => {
                        self.pending = None;
                        self.read_for = None;
                    }
                    Err(err) => self.events.push(PanelEvent::Error(err)),
                }
            }
            Target::Option(p, o) => {
                let Some(v) = self.rows.get(p).and_then(|r| controls::option_value(&r.def, o)) else { return };
                self.set_value(p, v, backend);
            }
            Target::Value(p) => {
                if !self.available(p) {
                    return;
                }
                let Some(row) = self.rows.get(p) else { return };
                if row.def.key == "folder" {
                    self.events.push(PanelEvent::Action(UiAction::PickOutputFolder));
                    return;
                }
                match controls::control_kind(&row.def) {
                    ControlKind::Choice => self.step_param(p, 1, backend),
                    ControlKind::Scalar => {
                        let text = controls::row_edit_text(row);
                        let select_all = self.is_scalar(p);
                        self.edit = Some(Edit { param: p, caret: text.len(), text, select_all });
                    }
                }
            }
            Target::About(item) => self.about_action(item, backend, now),
            Target::CopyError => {
                if let Some(error) = self.error_text() {
                    self.events.push(PanelEvent::CopyError(error.to_owned()));
                }
            }
            Target::Result(ResultAction::UseResult) => {
                if self.stop_rect(Stop::Result(ResultAction::UseResult)).is_none() || !self.finish_edit(backend) {
                    return;
                }
                match self.scope() {
                    Some(&Scope::File(i)) => self.events.push(PanelEvent::Result(i, ResultAction::UseResult)),
                    Some(Scope::Selection { .. }) => {
                        if let Err(e) = backend.import_results(&self.header.saved_sources) {
                            self.events.push(PanelEvent::Error(e));
                        }
                    }
                    _ => {}
                }
            }
            Target::Result(action) => {
                if let Some(&Scope::File(i)) = self.scope()
                    && ([self.original(), self.result()].into_iter().flatten().any(|r| r.actions().contains(&action))
                        || (action == ResultAction::Rerun && self.header.rerun_label.is_some())
                        || action == ResultAction::Remove)
                {
                    self.events.push(PanelEvent::Result(i, action));
                }
            }
            Target::More => {
                self.page += 1;
                self.stale = true;
            }
        }
        self.redraw = true;
    }

    fn about_action(&mut self, item: AboutItem, backend: &mut dyn Backend, now: f64) {
        let Some(about) = self.about.clone() else { return };
        match item {
            AboutItem::Formats => {
                if self.formats.is_empty() {
                    self.formats = backend.supported_formats();
                } else {
                    self.formats.clear();
                }
                self.page = 0;
                self.stale = true;
                self.redraw = true;
            }
            AboutItem::Version => {
                self.events.push(PanelEvent::Action(UiAction::CopyText(about.version_line(&self.renderer))));
                self.copied.set(1.0, now, false);
                self.copied_until = now + COPIED_FOR;
            }
            AboutItem::License => {}
            AboutItem::Notices => {
                if let Some(path) = about.notices {
                    self.events.push(PanelEvent::Action(UiAction::OpenFile(path)));
                }
            }
            AboutItem::Settings => {
                if let Err(err) = backend.reveal_settings_file() {
                    self.events.push(PanelEvent::Error(err));
                }
            }
            AboutItem::Releases => self.events.push(PanelEvent::Action(UiAction::OpenUrl(about.releases))),
        }
    }

    /// The copy did not happen (no clipboard): `VERSION` goes back at once.
    pub fn copy_failed(&mut self) {
        self.copied.snap(0.0);
        self.copied_until = f64::NEG_INFINITY;
        self.redraw = true;
    }

    // ---------------------------------------------------------------------------------------
    // Pointer (coordinates relative to the compartment: y from its top)

    fn target_at(&self, p: Point) -> Option<Target> {
        if self.header.more {
            return self
                .layout
                .hits
                .iter()
                .rev()
                .find(|(target, r)| matches!(target, Target::Result(_) | Target::ResultMore) && r.contains(p))
                .map(|h| h.0);
        }
        if let Some(handle) = self.trim_handle_at(p) {
            return Some(Target::TrimHandle(handle));
        }
        self.layout.hits.iter().rev().find(|(_, r)| r.contains(p)).map(|h| h.0)
    }

    /// Hover; returns the cursor the compartment wants there.
    pub fn pointer_moved(&mut self, p: Point, backend: &mut dyn Backend) -> CursorShape {
        if let Some(press) = self.press {
            self.drag(press, p, backend);
        }
        let hit = self.target_at(p);
        // Explanations stay available on labels and disabled Inherit/Reset, without enabling clicks.
        let hover = if self.header.more {
            hit
        } else {
            hit.or_else(|| self.layout.labels.iter().find(|(_, r)| r.contains(p)).map(|&(i, _)| Target::Value(i)))
                .or_else(|| self.stop_rect(Stop::Reset).filter(|r| r.contains(p)).map(|_| Target::Reset))
        };
        if hover != self.hover {
            self.hover = hover;
            self.redraw = true;
        }
        match (self.press, hit) {
            (Some(Press { scrubbing: true, .. }), _) => CursorShape::ColumnResize,
            (_, Some(Target::TrimHandle(_))) => CursorShape::ColumnResize,
            (_, Some(Target::Input)) => CursorShape::Text,
            (_, Some(Target::Tool(Tool::Range))) => CursorShape::Text,
            (_, Some(Target::Value(p))) if self.is_scalar(p) && self.edit.as_ref().is_none_or(|e| e.param != p) => {
                CursorShape::ColumnResize
            }
            (_, Some(Target::Value(p))) if self.edit.as_ref().is_some_and(|e| e.param == p) => CursorShape::Text,
            _ => CursorShape::Default,
        }
    }

    pub fn pointer_left(&mut self) {
        if self.hover.take().is_some() {
            self.redraw = true;
        }
    }

    /// A press in the compartment. Returns the stop it focuses, if any.
    pub fn press(&mut self, p: Point, kind: PointerKind, backend: &mut dyn Backend) -> Option<Stop> {
        let target = self.target_at(p);
        if self.editing_range && target != Some(Target::Tool(Tool::Range)) {
            self.editing_range = false;
            self.stale = true;
        }
        if self.header.more && target.is_none() {
            self.set_more(false);
            self.press = None;
            return None;
        }
        // A press elsewhere commits a pending edit.
        if self.edit.is_some()
            && !matches!(target, Some(Target::Apply | Target::Discard))
            && !matches!(target, Some(Target::Value(v)) if self.edit.as_ref().is_some_and(|e| e.param == v))
            && !self.finish_edit(backend)
        {
            self.press = None;
            return None;
        }
        let base = match target {
            Some(Target::Value(v)) if self.is_scalar(v) => self.rows.get(v).map(|r| r.value),
            _ => None,
        };
        self.press = Some(Press { target, at: p, last: p, kind, scrubbing: false, steps: 0.0, base });
        match target {
            Some(Target::ResultMore) => Some(Stop::ResultMore),
            Some(Target::Tool(tool)) => Some(Stop::Tool(tool)),
            Some(Target::Resolution(i)) => Some(Stop::Resolution(i)),
            Some(Target::FileTab(tab)) => Some(Stop::FileTab(tab)),
            Some(Target::PlayTrim) => Some(Stop::PlayTrim),
            Some(Target::TrimHandle(i)) => Some(Stop::Param(i)),
            Some(Target::Timeline) => {
                self.seek_trim(p.x, None, backend);
                None
            }
            Some(Target::Input) => Some(Stop::Input),
            Some(Target::Result(action)) => Some(Stop::Result(action)),
            Some(Target::Reset) => Some(Stop::Reset),
            Some(Target::CombinePdf) => Some(Stop::CombinePdf),
            Some(Target::CopyError) => Some(Stop::CopyError),
            Some(Target::Value(v) | Target::Option(v, _)) => Some(Stop::Param(v)),
            Some(Target::Tab(_)) => Some(Stop::Tabs),
            Some(Target::Chip(i)) => {
                if let Some(k) = self.layout.chip_order.iter().position(|&c| c == i) {
                    self.chip_focus = k;
                }
                Some(Stop::Chips)
            }
            _ => None,
        }
    }

    fn drag(&mut self, mut press: Press, p: Point, backend: &mut dyn Backend) {
        if let Some(target @ (Target::Timeline | Target::TrimHandle(_))) = press.target {
            let param = match target {
                Target::TrimHandle(i) => Some(i),
                _ => None,
            };
            if param.is_none() || press.scrubbing || (p.x - press.at.x).abs() > press.kind.slop() {
                press.scrubbing = true;
                self.press = Some(press);
                self.seek_trim(p.x, param, backend);
            }
            return;
        }
        let (Some(Target::Value(v)), Some(base)) = (press.target, press.base) else { return };
        if !press.scrubbing {
            if (p.x - press.at.x).abs() <= press.kind.slop() {
                return;
            }
            press.scrubbing = true;
            self.edit = None;
        }
        let line = self.layout.values.iter().find(|x| x.0 == v).map_or(p.y, |x| x.1.center().y);
        press.steps += controls::scrub_steps(p.x - press.last.x, (p.y - line).abs(), press.kind == PointerKind::Touch);
        press.last = p;
        self.press = Some(press);
        if let Some(row) = self.rows.get(v) {
            let next = controls::step(&row.def, base, press.steps.trunc() as i32);
            if next != row.value {
                self.set_value(v, next, backend);
            }
        }
        self.redraw = true;
    }

    /// Release: a click activates what it was pressed on (not after a scrub).
    pub fn release(&mut self, p: Point, backend: &mut dyn Backend, now: f64) {
        let Some(press) = self.press.take() else { return };
        if press.scrubbing {
            self.redraw = true;
            return;
        }
        if let Some(t) = press.target
            && self.target_at(p) == Some(t)
        {
            self.activate(t, backend, now);
        }
    }

    pub fn cancel_press(&mut self) {
        self.press = None;
    }

    /// The pointer is scrubbing a value.
    pub fn scrubbing(&self) -> bool {
        self.press.is_some_and(|p| p.scrubbing)
    }

    // ---------------------------------------------------------------------------------------
    // Accessibility

    /// Rows with their values, for the accessibility tree.
    pub fn rows(&self) -> &[Setting] {
        &self.rows
    }

    pub fn available(&self, p: usize) -> bool {
        controls::available(&self.rows, p)
    }

    pub fn tabs(&self) -> (&[GlobalTab], usize) {
        (&self.tabs, self.tab)
    }

    pub fn about(&self) -> Option<&About> {
        self.about.as_ref()
    }

    pub fn header_text(&self) -> String {
        match self.mode {
            Mode::Global => "Global defaults".to_owned(),
            _ => {
                let mut s = self.header.title.clone();
                if let Some(n) = &self.header.name {
                    s.push_str(n);
                }
                s
            }
        }
    }

    pub fn has_overrides(&self) -> bool {
        self.overrides
    }

    /// A typed but unparsed value can still be applied or discarded. The count
    /// is only known after validation, and a pin-only change may affect no files.
    pub fn pending(&self) -> Option<u64> {
        if self.mode == Mode::Global || self.mode == Mode::Closed {
            return None;
        }
        if let Some(edit) = &self.edit
            && let Some(row) = self.rows.get(edit.param)
            && edit.text != controls::row_edit_text(row)
        {
            return Some(0);
        }
        self.pending
    }

    /// Hit rect of a target (relative to the compartment top).
    pub fn target_rect(&self, target: Target) -> Option<Rect> {
        self.layout.hits.iter().find(|h| h.0 == target).map(|h| h.1)
    }

    /// Shown chips (codec indices) for the accessibility tree.
    pub fn chip_order(&self) -> &[usize] {
        &self.layout.chip_order
    }

    /// Chips behind `+N`.
    pub fn chips_hidden(&self) -> usize {
        self.layout.chips_hidden
    }

    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    /// `Reset` (session) or `Inherit` (file).
    pub fn reset_label(&self) -> &'static str {
        self.header.button
    }

    /// Parameter `p` shows its options side by side (a strip) rather than cycling.
    pub fn is_strip(&self, p: usize) -> bool {
        self.layout.hits.iter().any(|h| matches!(h.0, Target::Option(q, _) if q == p))
    }

    /// Keyboard focus on chip `i` (a codec index) while the chips have focus.
    pub fn focus_chip(&mut self, i: usize) {
        if let Some(k) = self.layout.chip_order.iter().position(|&c| c == i) {
            self.chip_focus = k;
            self.redraw = true;
        }
    }

    /// The chip with keyboard focus (a codec index).
    pub fn focused_chip(&self) -> Option<usize> {
        self.layout.chip_order.get(self.chip_focus).copied()
    }

    /// AccessKit `SetValue` on the filter input.
    pub fn set_query(&mut self, text: &str) {
        if let Some(f) = self.filter.as_mut().filter(|_| self.mode == Mode::Filter) {
            f.clear_query();
            f.insert(text);
            self.stale = true;
            self.redraw = true;
        }
    }
}

fn file_rerun_label(run: Option<RunState>, info: Option<&FileInfo>) -> Option<&'static str> {
    if info.is_some_and(|f| f.error.is_some()) {
        return Some("Retry");
    }
    match run {
        Some(RunState::Ready | RunState::Stopped) => Some("Start"),
        Some(RunState::Finished) => Some("Run again"),
        Some(RunState::Running | RunState::Queued | RunState::Paused) => None,
        None => info.and_then(|f| f.bytes_out.map(|_| "Run again")),
    }
}

fn selection_rerun_label(backend: &dyn Backend, files: &[FileIndex]) -> Option<&'static str> {
    let mut any_error = false;
    let mut any_active = false;
    let mut any_start = false;
    let mut any_finished = false;
    for &i in files {
        let info = backend.file(i);
        if info.as_ref().is_some_and(|f| f.error.is_some()) {
            any_error = true;
        }
        match backend.run_state(Some(i)) {
            Some(RunState::Running | RunState::Queued | RunState::Paused) => any_active = true,
            Some(RunState::Ready | RunState::Stopped) => any_start = true,
            Some(RunState::Finished) => any_finished = true,
            None => {
                if info.is_some_and(|f| f.bytes_out.is_some()) {
                    any_finished = true;
                }
            }
        }
    }
    if any_error && !any_active {
        Some("Retry")
    } else if any_start {
        Some("Start")
    } else if any_finished {
        Some("Run again")
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests;
