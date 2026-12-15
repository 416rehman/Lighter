//! The slab's state machine, independent of winit and wgpu.
//!
//! [`Ui`] consumes abstract input (pointer, keys, drag-and-drop, time), talks to the
//! [`Backend`], and builds a [`Scene`] per frame. Window effects (close, drag, resize, picker)
//! come out as [`UiAction`]s that the app executes. Headless tests drive the same type with
//! synthetic time, so every state can be rendered and asserted without a window.

pub mod a11y;
mod caption;
pub mod chrome;
mod compare;
mod file_tip;
pub mod gesture;
pub mod idle;
pub mod label;
mod loupe;
pub mod mosaic;
pub mod panel;
mod results;
mod run;
pub mod tiles;
mod transfer;

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::backend::{
    Backend, BackendError, BackendEvent, BackendStatus, FileIndex, GroupSummary, RunAction, RunState, Scope,
    Submission, SubmitSource, SurfaceData, Totals, Waker,
};
use crate::cells::CellMirror;
use crate::dragprobe::DragProbe;
use crate::layout::compartment::{self, CompartmentPlan, WindowMode};
use crate::layout::grid::neighbor;
use crate::layout::labels as label_rules;
use crate::layout::{
    Arrangement, FillOrder, LayoutMemory, NavDir, Orientation, PER_FILE_MAX, Point, PxRect, Rect, Tier,
    mosaic_geometry, resolve, tier, tile_at, tile_rects_px,
};
use crate::motion::{Fade, Spring, SpringParams, duration};
use crate::platform::transfer::ClipboardContent;
use crate::preview::{self, PreviewStore};
use crate::scene::{Layer, Scene, WindowShape};
use crate::text::TextSystem;
use crate::theme::{DIMMED_CANVAS_OPACITY, Rgba, TEXT_ZOOM_STEPS, color, geometry, group_display_name, typo};

pub use chrome::{Control, Hit, HitParams, ResizeDir, StripAction};
pub use gesture::PointerKind;
pub use results::ResultAction;

/// Transient messages replace the aggregate label for 2.4 s.
const NOTICE_DURATION: f64 = 2.4;
/// A drop that produces no files within this time returns the slab to IDLE.
const DROP_TIMEOUT: f64 = 2.0;
/// Double-click interval until the OS setting arrives (s).
const DOUBLE_CLICK: f64 = 0.5;
/// Work area assumed for preview sizing until the platform reports one (px).
const FALLBACK_WORK_PX: (u32, u32) = (1920, 1080);
/// A live resize settles this long after its last size (veil, compartment reconcile).
pub const RESIZE_SETTLE: f64 = 0.15;
/// A frame request with no matching size after this long was refused: inset instead.
const REFUSAL: f64 = 0.15;
/// Sizes within ±1 px of a request this recent are echoes of it, not user resizes.
const ECHO_WINDOW: f64 = 0.5;
const ECHO_SLOP: f32 = 1.0;
/// A touch scrub this close to the hover label's baseline moves the label bottom-right.
const SCRUB_LABEL_REACH: f32 = 120.0;
/// Consecutive presses of one kind that switch the posture.
const POSTURE_VOTES: i8 = 3;
/// Height of the per-group chip bar above grouped tiles.
const GROUP_BAR_H: f32 = 30.0;

/// Side effects the window layer performs.
#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    Close,
    Minimize,
    /// Maximize ⇄ restore (macOS: zoom).
    ToggleMaximize,
    /// Enter or leave full screen (F11, ⌃⌘F, the zoom dot on macOS or in full screen).
    ToggleFullscreen,
    /// Begin an OS window move (pointer is down).
    DragWindow,
    /// Begin an OS resize from an edge (pointer is down).
    Resize(ResizeDir),
    /// Open the window menu at a point (strip right-click; Wayland, GNOME `menu`).
    ShowWindowMenu(Point),
    OpenPicker,
    AddPdfs,
    SetCursor(CursorShape),
    /// Windows 11: the DWM border colour, carrying the drag-over rim; `None` removes the border
    /// (`DWMWA_COLOR_NONE`) while maximized or full screen, where the shader draws the rim.
    SetBorderColor(Option<Rgba>),
    /// Open the file's folder with the file selected (`Enter` on a tile).
    Reveal(PathBuf),
    /// Put text on the clipboard (result path or About version).
    CopyText(String),
    Paste,
    WriteClipboard(ClipboardContent, String, u64),
    Export(Vec<PathBuf>),
    /// Open a result or a document with its default app.
    OpenFile(PathBuf),
    /// Open a web page in the default browser (About · `RELEASES`).
    OpenUrl(String),
    /// The OS minimum inner size: 360 × 200, or 360 × (slab floor + `H_c`) while an open
    /// compartment grows the window.
    SetMinInnerSize((f32, f32)),
    /// The in-app text zoom changed (persisted in the window state).
    TextZoom(f32),
    /// Open a folder picker for `[output] folder`.
    PickOutputFolder,
    /// Ask confirmation before clearing a batch with unfinished files.
    ConfirmClearBatch {
        remaining: u64,
    },
    /// Combine selected images into a PDF file via Save dialog.
    CombineImagesToPdf(Vec<PathBuf>),
}

/// Commands that keys and native menus share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Command {
    Open,
    Settings,
    Paste,
    Undo,
    Redo,
    Close,
    ToggleFullscreen,
    TextBigger,
    TextSmaller,
    TextReset,
}

/// A focused text field (the compartment's numeric and filter inputs): the caret rect in
/// logical px, and whether it takes numbers (touch keyboards switch layout).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextField {
    pub caret: Rect,
    pub numeric: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CursorShape {
    Default,
    Resize(ResizeDir),
    /// Scrubbing a number or size left and right.
    ColumnResize,
    /// Over a text field.
    Text,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub logo: bool,
}

impl Modifiers {
    /// ⌘ on macOS, Ctrl elsewhere.
    pub fn command(self) -> bool {
        if cfg!(target_os = "macos") { self.logo } else { self.ctrl }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Escape,
    Enter,
    Space,
    Tab,
    Left,
    Right,
    Up,
    Down,
    Delete,
    Backspace,
    Home,
    End,
    F11,
    Char(char),
}

/// Keyboard focus; drawn as a 1 px `primary_ink` underline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Focus {
    Control(Control),
    Gear,
    AddFiles,
    GroupToggle,
    RemoveSelected,
    Batch(RunAction),
    /// IDLE: the whole slab is the drop target / picker button.
    Slab,
    Tile(usize),
    /// A stop inside the configuration compartment.
    Panel(panel::Stop),
}

/// How the window is shaped and bordered on this platform.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiOptions {
    pub shape: WindowShape,
    /// The OS draws the 1 px border (Windows 11 DWM); the rim is sent as [`UiAction::SetBorderColor`].
    pub os_border: bool,
    pub reduced_motion: bool,
    /// Show "engine not connected" when the backend is missing (debug builds).
    pub show_backend_status: bool,
}

impl Default for UiOptions {
    fn default() -> Self {
        UiOptions {
            shape: WindowShape::Shader { radius: geometry::CORNER_RADIUS },
            os_border: false,
            reduced_motion: false,
            show_backend_status: cfg!(debug_assertions),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Press {
    at: Point,
    hit: Hit,
    kind: PointerKind,
    dragging: bool,
    /// Pressed inside the compartment: the panel owns it.
    in_panel: bool,
}

#[derive(Debug)]
struct Notice {
    text: String,
    fade: Fade,
    until: f64,
    seq: u64,
}

/// A rejected drop stays readable on the idle screen. With usable files the warning
/// shares no space with the result labels and expires without another input.
struct Unsupported {
    text: String,
    until: Option<f64>,
}

/// Grow presentation: the window carries the compartment below a UI-owned slab.
#[derive(Debug)]
struct Grow {
    /// The UI owns the slab height; in Grow the window is `slab_h + H_c`.
    slab_h: f32,
    /// The window is moving from `from_h` to `to_h` tall, and the compartment's shown height
    /// follows the window's real height from `shown_from` to `shown_to`, so slab and
    /// compartment always tile the frame the OS actually has.
    moving: bool,
    from_h: f32,
    to_h: f32,
    shown_from: f32,
    shown_to: f32,
    /// Shown height while the window is not moving (snapped, or sprung when only the split
    /// changes).
    shown: Spring,
    /// `(H_c, h_min)` the current target was planned for.
    planned_for: (f32, f32),
    closing: bool,
}

impl Grow {
    fn new(slab_h: f32, shown: f32) -> Grow {
        Grow {
            slab_h,
            moving: false,
            from_h: 0.0,
            to_h: 0.0,
            shown_from: shown,
            shown_to: shown,
            shown: Spring::new(SpringParams::STRUCTURE, shown).with_precision(0.05),
            planned_for: (-1.0, -1.0),
            closing: false,
        }
    }

    /// Compartment height shown in a window `h` tall.
    fn shown_at(&self, h: f32) -> f32 {
        if self.moving && (self.to_h - self.from_h).abs() >= 0.5 {
            let p = ((h - self.from_h) / (self.to_h - self.from_h)).clamp(0.0, 1.0);
            self.shown_from + (self.shown_to - self.shown_from) * p
        } else if self.moving {
            self.shown_to
        } else {
            self.shown.value()
        }
    }
}

/// The window frame being driven: top and height on the structure spring.
#[derive(Clone, Copy, Debug)]
struct Drive {
    y: Spring,
    h: Spring,
}

/// The configuration compartment's presentation. Normal windows grow by it (the
/// window frame rides the structure spring, sampled at the predicted present time); fixed
/// frames, and windows whose size requests go unanswered, inset it into the slab instead.
#[derive(Debug)]
struct Compartment {
    open: bool,
    /// Content height `H_c` and the least that must show without paging (`H_c` when unset).
    h_c: f32,
    h_min: Option<f32>,
    /// Inset presentation: the shown height on the structure spring.
    inset: Spring,
    grow: Option<Grow>,
    drive: Option<Drive>,
    /// Window top when the compartment opened, and the top the open moved it to.
    open_top: f32,
    opened_top: f32,
    /// A size request went unanswered for 150 ms: inset until the compartment closes.
    refused: bool,
    /// Recent frame requests (echo recognition) and when each was made.
    requests: Vec<(Rect, f64)>,
    /// Since when a request that changes the size has had no answer.
    unanswered_since: Option<f64>,
    /// Last resize nobody requested; the window height is not driven within 150 ms of it.
    user_resized_at: f64,
    /// Bring the window back to `slab_h + H_c` once the user's resize settles.
    reconcile: bool,
    /// Last frame handed to the window (steps under 1 px are skipped).
    last_sent: Option<Rect>,
    /// Last minimum size handed to the window.
    min_sent: (f32, f32),
    /// Window height and slab when a fixed mode took over an open Grow (restoring returns to
    /// that frame, which already carries the compartment).
    normal_split: Option<(f32, f32)>,
}

impl Compartment {
    fn new() -> Compartment {
        Compartment {
            open: false,
            h_c: 0.0,
            h_min: None,
            inset: Spring::new(SpringParams::STRUCTURE, 0.0).with_precision(0.05),
            grow: None,
            drive: None,
            open_top: 0.0,
            opened_top: 0.0,
            refused: false,
            requests: Vec::new(),
            unanswered_since: None,
            user_resized_at: f64::NEG_INFINITY,
            reconcile: false,
            last_sent: None,
            min_sent: geometry::WINDOW_MIN,
            normal_split: None,
        }
    }

    fn is_echo(&self, size: (f32, f32)) -> bool {
        self.requests.iter().any(|(r, _)| (r.w - size.0).abs() <= ECHO_SLOP && (r.h - size.1).abs() <= ECHO_SLOP)
    }

    fn h_min(&self) -> f32 {
        self.h_min.unwrap_or(self.h_c).min(self.h_c)
    }
}

/// Inputs the slab layout is a pure function of (with [`LayoutMemory`]).
#[derive(Clone, Copy, Debug, PartialEq)]
struct LayoutKey {
    slab_px: PxRect,
    scale_bits: u32,
    text_scale_bits: u32,
    tier: Tier,
    n: usize,
    groups: u64,
    generation: u64,
    grouped_tiles: bool,
    group_chip_key: u64,
}

pub struct Ui {
    backend: Box<dyn Backend>,
    waker: Waker,
    pub(crate) text: TextSystem,
    pub(crate) previews: PreviewStore,
    import_previews: Vec<compare::Job<(FileIndex, crate::backend::Preview)>>,
    pub(crate) mirror: CellMirror,
    events: Vec<BackendEvent>,
    options: UiOptions,
    size: (f32, f32),
    scale: f32,
    text_scale: f32,
    /// OS text scale `t_os` and in-app zoom `z`; `text_scale = clamp(t_os·z, 1, 3)`.
    os_text_scale: f32,
    text_zoom: f32,
    touch: bool,
    /// Tablet mode (Windows `SM_CONVERTIBLESLATEMODE` = 0) holds touch posture on.
    tablet: bool,
    /// Consecutive presses: positive by touch, negative by mouse or pen.
    posture_votes: i8,
    mode: WindowMode,
    /// The window monitor's work area and the window's outer top-left, logical, in one
    /// coordinate space (the platform layer puts the work area's origin at (0, 0)).
    work_area: Option<Rect>,
    origin: Option<Point>,
    /// Time from `update` until the frame reaches the screen (frame requests sample there).
    present_lead: f64,
    frame_request: Option<Rect>,
    /// Strip double-click: the OS interval (s), slop (px) and action.
    double_click: f64,
    double_click_slop: f32,
    strip_action: StripAction,
    gestures: gesture::Recognizer,
    loupe: Option<loupe::Loupe>,
    /// The focused text field (IME and touch keyboard).
    text_field: Option<TextField>,
    /// Accessibility bounds must update in this frame (resize, DPI, mode, compartment).
    a11y_urgent: bool,
    now: f64,
    last_step: f64,
    pointer: Option<Point>,
    hit: Hit,
    press: Option<Press>,
    last_click: Option<(f64, Point)>,
    mods: Modifiers,
    actions: Vec<UiAction>,
    cursor: CursorShape,
    caption: caption::Caption,
    batch: Option<RunState>,
    chrome: chrome::Chrome,
    idle: idle::IdleField,
    tiles: Vec<tiles::Tile>,
    departing: Vec<tiles::Tile>,
    mosaic: mosaic::MosaicModel,
    tier: Tier,
    memory: LayoutMemory,
    orientation: Orientation,
    arrangement: Arrangement,
    /// The slab in px when the tiles were laid out (hit testing).
    grid_area: PxRect,
    laid_out_for: Option<LayoutKey>,
    /// Last change of the window size or scale (the adaptive veil waits 150 ms after it).
    resized_at: f64,
    labels: label::LabelMetrics,
    slot: label::Slot,
    /// Tile the pointer last left, and when (its slot label lingers 400 ms).
    hover_left: Option<(usize, f64)>,
    notice_seq: u64,
    totals: Totals,
    groups: Vec<GroupSummary>,
    file_tip: Option<file_tip::FileTip>,
    hovered_tile: Option<usize>,
    drag: Option<DragProbe>,
    drag_paths: Vec<PathBuf>,
    drag_dirty: bool,
    /// The session's opacity: 0.35 while files are dragged over it, 180 ms each way.
    drag_dim: Fade,
    pending_drop: Vec<PathBuf>,
    paste_job: Option<std::sync::mpsc::Receiver<crate::backend::PasteResult>>,
    export_job: Option<crate::backend::ExportJob>,
    copied_rim: bool,
    copy_feedback: Option<&'static str>,
    awaiting_files: Option<f64>,
    notice: Option<Notice>,
    unsupported: Option<Unsupported>,
    focus: Option<Focus>,
    focus_visible: bool,
    compartment: Compartment,
    /// The compartment's content.
    panel: panel::Panel,
    /// `(H_c, h_min)` the panel last asked for, while it is open.
    panel_reported: Option<(f32, f32)>,
    /// The rest of the session dims while a scope is selected (180 ms each way).
    selection_fade: Fade,
    /// The selection drawn (kept while it fades out).
    selection: panel::Selection,
    /// The rest of the session's opacity follows this from 1 to 0.35 (a selection, not a match).
    dim_fade: Fade,
    /// Groups whose session scope sets values, and the settings generation they were read at.
    band_pips: Vec<u8>,
    pips_read: Option<(u64, u64)>,
    last_border: Option<Option<Rgba>>,
    a11y_generation: u64,
    a11y_dirty: bool,
    /// Session phase and whole percent last exposed to accessibility.
    a11y_progress: (u64, Option<u8>),
    /// Selected tiles for multi-selection (`Ctrl/Cmd`, `Shift`, group chip).
    selected: BTreeSet<FileIndex>,
    selection_anchor: Option<FileIndex>,
    grouped_tiles: bool,
    group_bar: Vec<(u8, Rect)>,
    hovered_group_chip: Option<u8>,
    /// Pointer input changed pixels without starting an animation (hovered tile or square).
    redraw: bool,
}

impl Ui {
    pub fn new(mut backend: Box<dyn Backend>, mut text: TextSystem, options: UiOptions, waker: Waker, now: f64) -> Ui {
        backend.connect(waker.clone());
        let labels = label::LabelMetrics::new(&mut text, 1.0);
        Ui {
            backend,
            waker,
            text,
            previews: PreviewStore::new(2048),
            import_previews: Vec::new(),
            mirror: CellMirror::new(),
            events: Vec::new(),
            options,
            size: geometry::WINDOW_DEFAULT,
            scale: 1.0,
            text_scale: 1.0,
            os_text_scale: 1.0,
            text_zoom: 1.0,
            touch: false,
            tablet: false,
            posture_votes: 0,
            mode: WindowMode::Normal,
            work_area: None,
            origin: None,
            present_lead: 0.0,
            frame_request: None,
            double_click: DOUBLE_CLICK,
            double_click_slop: geometry::DRAG_SLOP,
            strip_action: StripAction::Zoom,
            gestures: gesture::Recognizer::default(),
            loupe: None,
            text_field: None,
            a11y_urgent: false,
            now,
            last_step: now,
            pointer: None,
            hit: Hit::Outside,
            press: None,
            last_click: None,
            mods: Modifiers::default(),
            actions: Vec::new(),
            cursor: CursorShape::Default,
            caption: caption::Caption::default(),
            batch: None,
            chrome: chrome::Chrome::new(),
            idle: idle::IdleField::new(now),
            tiles: Vec::new(),
            departing: Vec::new(),
            mosaic: mosaic::MosaicModel::new(),
            tier: Tier::Idle,
            memory: LayoutMemory::default(),
            orientation: Orientation::Landscape,
            arrangement: Arrangement::Idle,
            grid_area: PxRect::default(),
            laid_out_for: None,
            resized_at: f64::NEG_INFINITY,
            labels,
            slot: label::Slot::default(),
            hover_left: None,
            notice_seq: 0,
            totals: Totals::default(),
            groups: Vec::new(),
            file_tip: None,
            hovered_tile: None,
            drag: None,
            drag_paths: Vec::new(),
            drag_dirty: false,
            drag_dim: Fade::with_durations(1.0, duration::FADE_IN, duration::FADE_IN),
            pending_drop: Vec::new(),
            paste_job: None,
            export_job: None,
            copied_rim: false,
            copy_feedback: None,
            awaiting_files: None,
            notice: None,
            unsupported: None,
            focus: None,
            focus_visible: false,
            compartment: Compartment::new(),
            panel: panel::Panel::new(),
            panel_reported: None,
            selection_fade: Fade::with_durations(0.0, duration::FADE_IN, duration::FADE_IN),
            selection: panel::Selection::default(),
            dim_fade: Fade::with_durations(0.0, duration::FADE_IN, duration::FADE_IN),
            band_pips: Vec::new(),
            pips_read: None,
            last_border: None,
            a11y_generation: 1,
            a11y_dirty: false,
            a11y_progress: (0, None),
            selected: BTreeSet::new(),
            selection_anchor: None,
            grouped_tiles: false,
            group_bar: Vec::new(),
            hovered_group_chip: None,
            redraw: false,
        }
    }

    /// Forgets atlas positions after the GPU device was recreated.
    pub fn reset_preview_residency(&mut self) {
        self.previews.reset_residency();
    }

    /// Largest preview atlas the GPU allows (set once the device exists).
    pub fn set_preview_atlas_limit(&mut self, max_texture: u32) {
        let size = max_texture.clamp(1024, 4096);
        if size != self.previews.atlas_size() && self.previews.is_empty() {
            self.previews = PreviewStore::new(size);
        }
    }

    pub fn options(&self) -> UiOptions {
        self.options
    }

    /// How the window is shaped and bordered, once the GPU surface says what it can present
    /// (the CPU first frame starts from the platform's usual answer).
    pub fn set_window_shape(&mut self, shape: WindowShape, os_border: bool) {
        if (shape, os_border) == (self.options.shape, self.options.os_border) {
            return;
        }
        self.options.shape = shape;
        self.options.os_border = os_border;
        // The OS border colour is sent again on the next update when the OS draws it.
        self.last_border = None;
        self.redraw = true;
    }

    /// Starts IDLE settled instead of with its window-open intro: a cold start's first frame
    /// is the finished composition. The intro still plays when IDLE returns.
    pub fn skip_intro(&mut self) {
        self.idle.skip_intro(self.now);
    }

    pub fn tier(&self) -> Tier {
        self.tier
    }

    pub fn size(&self) -> (f32, f32) {
        self.size
    }

    /// How the slab shows its files (tiles with their grid, the compact mosaic, the mosaic).
    pub fn arrangement(&self) -> Arrangement {
        self.arrangement
    }

    pub fn orientation(&self) -> Orientation {
        self.orientation
    }

    /// The current percent-label decision of tiers 3-100 (`None` outside them).
    pub fn percent_labels(&self) -> Option<bool> {
        self.memory.percent_labels
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn backend_status(&self) -> BackendStatus {
        self.backend.status()
    }

    pub fn set_reduced_motion(&mut self, reduced: bool) {
        self.options.reduced_motion = reduced;
    }

    /// Logical inner size and scale factor (per-monitor DPI). A size that no frame request of
    /// the compartment explains (beyond a ±1 px echo) is a user resize.
    pub fn set_size(&mut self, size: (f32, f32), scale: f32) {
        if size == self.size && scale == self.scale {
            return;
        }
        if (size.0 - self.size.0).abs() > ECHO_SLOP || (size.1 - self.size.1).abs() > ECHO_SLOP {
            self.observe_resize(size);
        }
        self.size = size;
        self.scale = scale;
        self.resized_at = self.now;
        self.a11y_dirty = true;
        self.a11y_urgent = true;
    }

    fn observe_resize(&mut self, size: (f32, f32)) {
        let now = self.now;
        let old_h = self.size.1;
        let c = &mut self.compartment;
        c.requests.retain(|(_, t)| now - t <= ECHO_WINDOW);
        if c.is_echo(size) {
            c.unanswered_since = None;
            return;
        }
        self.frame_request = None;
        c.requests.clear();
        let Some(g) = &mut c.grow else { return };
        // Nobody asked for this size: the user (or the OS) is resizing. Stop driving the height.
        c.user_resized_at = now;
        c.drive = None;
        c.unanswered_since = None;
        if g.closing {
            // Finish the close inside the frame the user chose.
            let shown = g.shown_at(old_h);
            c.grow = None;
            c.inset.snap(shown);
            c.inset.set_target(0.0);
            return;
        }
        if g.moving {
            g.moving = false;
            g.shown.snap(g.shown_to);
        }
        if (size.1 - old_h).abs() > ECHO_SLOP {
            g.slab_h = (size.1 - g.shown.target()).max(geometry::DRAG_STRIP);
        }
        c.reconcile = true;
    }

    /// Text scale reported by the OS (`t_os`, 1-2.25). The effective scale
    /// multiplies the in-app zoom.
    pub fn set_text_scale(&mut self, t_os: f32) {
        self.os_text_scale = t_os.max(1.0);
        self.apply_text_scale();
    }

    /// In-app text zoom `z` (restored from the window state).
    pub fn set_text_zoom(&mut self, z: f32) {
        self.text_zoom = z.clamp(1.0, TEXT_ZOOM_STEPS[TEXT_ZOOM_STEPS.len() - 1]);
        self.apply_text_scale();
    }

    pub fn text_zoom(&self) -> f32 {
        self.text_zoom
    }

    fn apply_text_scale(&mut self) {
        let t = (self.os_text_scale * self.text_zoom).clamp(1.0, label_rules::TEXT_SCALE_MAX as f32);
        if t != self.text_scale {
            self.text_scale = t;
            self.labels = label::LabelMetrics::new(&mut self.text, t);
            self.a11y_dirty = true;
        }
    }

    /// Effective text scale `t = clamp(t_os × z, 1, 3)`.
    pub fn text_scale(&self) -> f32 {
        self.text_scale
    }

    /// Steps the in-app zoom (`Ctrl/⌘ + = − 0`) and says so in a transient message.
    fn zoom_text(&mut self, step: i32) {
        let z = self.text_zoom;
        let next = match step {
            0 => Some(1.0),
            s if s > 0 => TEXT_ZOOM_STEPS.iter().copied().find(|&v| v > z + 1e-3),
            _ => TEXT_ZOOM_STEPS.iter().rev().copied().find(|&v| v < z - 1e-3),
        };
        if let Some(n) = next
            && n != z
        {
            self.set_text_zoom(n);
            self.actions.push(UiAction::TextZoom(n));
        }
        self.show_notice(format!("Text {}%", (self.text_zoom * 100.0).round()));
    }

    /// Touch posture: 44 px targets, the 12 px resize band, the dot gap 8 → 16.
    pub fn set_touch_posture(&mut self, touch: bool) {
        if touch != self.touch {
            self.touch = touch;
            self.chrome.set_touch(touch);
            self.a11y_dirty = true;
        }
    }

    pub fn touch_posture(&self) -> bool {
        self.touch
    }

    /// Tablet mode holds touch posture on; leaving it hands the posture back to the votes.
    pub fn set_tablet_mode(&mut self, tablet: bool) {
        self.tablet = tablet;
        if tablet {
            self.set_touch_posture(true);
        } else if self.posture_votes <= 0 {
            self.set_touch_posture(false);
        }
    }

    /// Three consecutive touch presses turn touch posture on, three mouse presses off.
    fn vote_posture(&mut self, kind: PointerKind) {
        if kind == PointerKind::Touch {
            self.posture_votes = self.posture_votes.max(0).saturating_add(1);
            if self.posture_votes >= POSTURE_VOTES {
                self.set_touch_posture(true);
            }
        } else {
            self.posture_votes = self.posture_votes.min(0).saturating_sub(1);
            if self.posture_votes <= -POSTURE_VOTES && !self.tablet {
                self.set_touch_posture(false);
            }
        }
    }

    /// What a pointer at `p` would hit now.
    pub fn hit_test_at(&self, p: Point) -> Hit {
        chrome::hit_test(p, self.size, self.hit_params())
    }

    /// Geometry the chrome targets follow now (also the Windows `WM_NCHITTEST` snapshot).
    pub fn hit_params(&self) -> HitParams {
        HitParams {
            batch: self.batch,
            has_selection: !self.selected.is_empty(),
            can_group_tiles: self.can_group_tiles(),
            grouped_tiles: self.grouped_tiles,
            ..HitParams::new(self.mode, self.touch, self.chrome.gap())
        }
    }

    pub(crate) fn can_group_tiles(&self) -> bool {
        self.tier.is_per_file() && self.groups.len() >= 2
    }

    #[cfg(test)]
    pub(crate) fn grouped_tiles_active(&self) -> bool {
        self.grouped_tiles && !self.group_bar.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn group_chips(&self) -> &[(u8, Rect)] {
        &self.group_bar
    }

    pub(crate) fn group_tile_count(&self, group: u8) -> usize {
        self.tiles.iter().filter(|t| self.tile_group(t.index) == group).count()
    }

    pub(crate) fn is_group_selected(&self, group: u8) -> bool {
        let mut any = false;
        for t in &self.tiles {
            if self.tile_group(t.index) == group {
                any = true;
                if !self.selected.contains(&t.index) {
                    return false;
                }
            }
        }
        any
    }

    fn tile_group(&self, index: FileIndex) -> u8 {
        self.mirror
            .get(index)
            .map(|c| c.group())
            .or_else(|| self.tiles.iter().find(|t| t.index == index).and_then(|t| t.info.as_ref().map(|i| i.group)))
            .unwrap_or(0)
    }

    fn group_label(&self, group: u8) -> String {
        match self.groups.iter().find(|g| g.group == group).map(|g| g.name.as_str()).filter(|s| !s.is_empty()) {
            Some(name) => {
                let mut chars = name.chars();
                chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
            }
            None => group_display_name(group).to_owned(),
        }
    }

    fn reorder_tiles(&mut self) {
        if self.grouped_tiles && self.groups.len() >= 2 {
            let order: Vec<(FileIndex, u8)> = self.tiles.iter().map(|t| (t.index, self.tile_group(t.index))).collect();
            self.tiles.sort_by_key(|t| {
                let g = order.iter().find(|(id, _)| *id == t.index).map_or(0, |x| x.1);
                (g, t.index)
            });
        } else {
            self.tiles.sort_by_key(|t| t.index);
        }
    }

    fn toggle_grouped_tiles(&mut self) {
        let focused_index = match self.focus {
            Some(Focus::Tile(slot)) => self.tiles.get(slot).map(|t| t.index),
            _ => None,
        };
        self.grouped_tiles = !self.grouped_tiles;
        self.reorder_tiles();
        if let Some(id) = focused_index {
            self.focus = self.tiles.iter().position(|t| t.index == id).map(Focus::Tile);
        }
        self.hovered_tile = None;
        self.hover_left = None;
        self.hovered_group_chip = None;
        self.laid_out_for = None;
        if let Some(p) = self.pointer {
            self.hit = self.hit_test_at(p);
        }
        self.redraw = true;
        self.a11y_dirty = true;
    }

    pub fn set_output_folder(&mut self, folder: Option<PathBuf>) {
        let text = folder.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let res = self.backend.set_text(Scope::Output, "folder", &text).map(|_| ());
        self.report(res);
        self.redraw = true;
    }

    pub fn confirm_clear_batch(&mut self) {
        self.selected.clear();
        self.selection_anchor = None;
        self.grouped_tiles = false;
        let result = self.backend.run_action(RunAction::Clear, None);
        if result.is_ok() {
            self.file_tip = None;
            self.press = None;
        }
        if let Some(p) = self.pointer {
            self.hit = self.hit_test_at(p);
        }
        self.report(result);
        self.redraw = true;
        self.a11y_dirty = true;
    }

    pub(super) fn remove_files(&mut self, files: &[FileIndex]) {
        if files.is_empty() {
            return;
        }
        let unique_removed = files.iter().collect::<BTreeSet<_>>().len();
        if unique_removed >= self.file_count() {
            self.grouped_tiles = false;
        }
        for &i in files {
            self.selected.remove(&i);
        }
        if let Some(anchor) = self.selection_anchor
            && files.contains(&anchor)
        {
            self.selection_anchor = self.selected.iter().next().copied();
        }
        match self.panel.scope().cloned() {
            Some(Scope::File(i)) if files.contains(&i) => self.close_panel(),
            Some(Scope::Selection { files: sel_files, group }) => {
                let remaining: Vec<FileIndex> = sel_files.into_iter().filter(|i| !files.contains(i)).collect();
                match remaining.as_slice() {
                    [] => self.close_panel(),
                    [single] => self.open_scope(Scope::File(*single)),
                    _ => self.open_scope(Scope::Selection { files: remaining, group }),
                }
            }
            _ => {}
        }
        let result = self.backend.remove(files);
        if let Some(p) = self.pointer {
            self.hit = self.hit_test_at(p);
        }
        self.report(result);
        self.redraw = true;
        self.a11y_dirty = true;
    }

    fn sync_selection_panel(&mut self) {
        match self.selected.len() {
            0 => self.close_panel(),
            1 => {
                let file = *self.selected.iter().next().expect("non-empty");
                self.open_scope(Scope::File(file));
            }
            _ => {
                let files: Vec<FileIndex> = self.selected.iter().copied().collect();
                self.open_scope(Scope::Selection { files, group: None });
            }
        }
    }

    pub(crate) fn select_group_tiles(&mut self, group: u8) {
        let group_files: Vec<FileIndex> =
            self.tiles.iter().filter(|t| self.tile_group(t.index) == group).map(|t| t.index).collect();
        if group_files.is_empty() {
            return;
        }
        let all_selected = group_files.iter().all(|id| self.selected.contains(id));
        if self.mods.command() {
            if all_selected {
                for id in &group_files {
                    self.selected.remove(id);
                }
            } else {
                self.selected.extend(group_files.iter().copied());
            }
            self.selection_anchor = self.selected.iter().next().copied();
        } else if all_selected && self.selected.len() == group_files.len() {
            self.selected.clear();
            self.selection_anchor = None;
        } else {
            self.selected = group_files.iter().copied().collect();
            self.selection_anchor = self.selected.iter().next().copied();
        }
        match self.selected.len() {
            0 => self.close_panel(),
            1 => {
                let file = *self.selected.iter().next().expect("non-empty");
                self.open_scope(Scope::File(file));
            }
            _ => {
                let files: Vec<FileIndex> = self.selected.iter().copied().collect();
                let open_group = (!self.mods.command()).then_some(group);
                self.open_scope(Scope::Selection { files, group: open_group });
            }
        }
        if let Some(p) = self.pointer {
            self.hit = self.hit_test_at(p);
        }
        self.redraw = true;
        self.a11y_dirty = true;
    }

    /// The OS double-click interval (s) and slop (logical px).
    pub fn set_double_click(&mut self, interval: f64, slop: f32) {
        self.double_click = interval.clamp(0.1, 2.0);
        self.double_click_slop = slop.max(1.0);
    }

    /// What a strip double-click does (the OS setting).
    pub fn set_strip_double_click(&mut self, action: StripAction) {
        self.strip_action = action;
    }

    /// The window's mode as the OS reports it. Call it before [`Ui::set_size`] with
    /// the size that came with the new mode. Fixed-frame modes inset an open compartment.
    pub fn set_window_mode(&mut self, mode: WindowMode) {
        if mode == self.mode {
            return;
        }
        if mode.fixed_frame() {
            // A request sampled before maximize can still be waiting for the next paint.
            self.frame_request = None;
            let h = self.size.1;
            let c = &mut self.compartment;
            c.requests.clear();
            if let Some(g) = c.grow.take() {
                let shown = g.shown_at(h);
                if c.open && !g.moving && !g.closing {
                    c.normal_split = Some((h, g.slab_h));
                }
                c.inset.snap(shown);
                c.drive = None;
                c.unanswered_since = None;
                c.reconcile = false;
            }
        }
        self.mode = mode;
        self.a11y_dirty = true;
        self.a11y_urgent = true;
    }

    pub fn window_mode(&self) -> WindowMode {
        self.mode
    }

    /// Maximized or restored (a shorthand for [`Ui::set_window_mode`]).
    pub fn set_maximized(&mut self, maximized: bool) {
        let mode = match (maximized, self.mode) {
            (true, _) => WindowMode::Maximized,
            (false, WindowMode::Maximized) => WindowMode::Normal,
            (false, m) => m,
        };
        self.set_window_mode(mode);
    }

    /// The window monitor's work area and the window's outer top-left, logical, in one
    /// coordinate space whose origin the platform layer chooses (the work area's top-left).
    /// They size previews and plan the compartment. `None` when unknown
    /// (Wayland reports neither).
    pub fn set_placement(&mut self, origin: Option<Point>, work: Option<Rect>) {
        self.origin = origin;
        self.work_area = work;
    }

    /// How long after [`Ui::update`] the frame is expected on screen; window frames are sampled
    /// there so the window and its content arrive together.
    pub fn set_present_lead(&mut self, lead: f64) {
        self.present_lead = lead.clamp(0.0, 0.05);
    }

    /// The window frame to apply before this frame is built, in [`Ui::set_placement`]
    /// coordinates (one atomic move-and-resize).
    pub fn take_frame_request(&mut self) -> Option<Rect> {
        self.frame_request.take()
    }

    /// The frame the window has with the compartment closed (what placement memory saves and
    /// what closing returns to); `None` when the compartment is not growing the window.
    pub fn rest_frame(&self) -> Option<Rect> {
        let g = self.compartment.grow.as_ref()?;
        let o = self.origin.unwrap_or_default();
        let c = &self.compartment;
        Some(compartment::close_frame(
            Rect::new(o.x, o.y, self.size.0, self.size.1),
            g.slab_h,
            c.open_top,
            c.opened_top,
        ))
    }

    /// The compartment owner reports its open state and content height `H_c`. In
    /// a normal window the window grows by it on the structure spring; maximized, full-screen
    /// or arranged windows inset it into the slab. The gear rotates to 60°.
    pub fn set_compartment(&mut self, open: bool, height: f32) {
        let c = &mut self.compartment;
        if !open {
            c.h_min = None;
        } else if !c.open {
            c.refused = false;
        }
        c.open = open;
        c.h_c = height.max(0.0);
        self.chrome.set_gear_open(open);
        self.a11y_dirty = true;
        self.a11y_urgent = true;
    }

    /// Height that must show without paging (one scope row plus its header); `H_c` unless set.
    pub fn set_compartment_min_height(&mut self, h_min: f32) {
        self.compartment.h_min = Some(h_min.max(0.0));
    }

    fn slab_floor(&self) -> f32 {
        compartment::slab_floor(f64::from(self.text_scale)) as f32
    }

    /// The open compartment grows a normal window or fits inside its current frame
    /// in other modes. Returns `None` when closed.
    pub fn compartment_plan(&self) -> Option<CompartmentPlan> {
        let c = &self.compartment;
        if !c.open {
            return None;
        }
        let o = self.origin.unwrap_or_default();
        let (mode, slab_h) = match &c.grow {
            Some(g) => (self.mode, g.slab_h),
            // Inset in the current frame: a fixed mode, or a refused request (fixed in effect).
            None if self.mode.fixed_frame() => (self.mode, self.size.1),
            None => (WindowMode::Arranged, self.size.1),
        };
        let window = Rect::new(o.x, o.y, self.size.0, slab_h);
        Some(compartment::compartment_plan(window, self.work_area, mode, c.h_c, c.h_min(), self.slab_floor()))
    }

    /// Compartment height shown now.
    fn compartment_shown(&self) -> f32 {
        let c = &self.compartment;
        let shown = match &c.grow {
            Some(g) => g.shown_at(self.size.1),
            None => c.inset.value(),
        };
        shown.clamp(0.0, self.size.1)
    }

    fn compartment_animating(&self) -> bool {
        let c = &self.compartment;
        !c.inset.is_settled()
            || c.drive.is_some()
            || c.grow.as_ref().is_some_and(|g| g.moving || g.closing || !g.shown.is_settled())
    }

    /// Advances the compartment's presentation one frame.
    fn step_compartment(&mut self, dt: f32) {
        let (now, reduced) = (self.now, self.reduced());
        let c = &mut self.compartment;
        if let Some(since) = c.unanswered_since
            && now - since > REFUSAL
            && let Some(g) = c.grow.take()
        {
            tracing::info!("window size request not honoured; the compartment insets");
            c.inset.snap(g.shown_at(self.size.1));
            c.refused = c.open;
            c.drive = None;
            c.unanswered_since = None;
            c.reconcile = false;
        }
        let grows = !self.mode.fixed_frame() && !self.compartment.refused;
        if grows {
            self.step_grow();
        } else {
            let target = self.compartment_plan().map_or(0.0, |p| p.shown_h);
            self.compartment.inset.set_target(target);
        }
        let c = &mut self.compartment;
        c.inset.step_with(dt, reduced);
        if let Some(g) = &mut c.grow {
            g.shown.step_with(dt, reduced);
        }
        self.drive_frame(dt);
        self.finish_grow();
        self.sync_min_size();
    }

    fn step_grow(&mut self) {
        let now = self.now;
        let h = self.size.1;
        let top = self.origin.map_or(0.0, |o| o.y);
        let frozen = now < self.compartment.user_resized_at + RESIZE_SETTLE;
        let c = &mut self.compartment;
        let key = (c.h_c, c.h_min());
        match &mut c.grow {
            None if c.open => {
                let mut g = Grow::new(h, 0.0);
                match c.normal_split.take() {
                    // Restored to the grown frame it had: the window already carries it.
                    Some((hn, slab)) if (hn - h).abs() <= ECHO_SLOP => g = Grow::new(slab, h - slab),
                    _ => {
                        g.shown.snap(c.inset.value().min(h));
                        g.slab_h = h;
                        c.open_top = top;
                    }
                }
                c.inset.snap(0.0);
                c.grow = Some(g);
            }
            None => return,
            Some(g) if !c.open && !g.closing => {
                // Close: back to `slab_h` tall, at the top captured on open unless moved.
                let o = self.origin.unwrap_or_default();
                let frame =
                    compartment::close_frame(Rect::new(o.x, o.y, self.size.0, h), g.slab_h, c.open_top, c.opened_top);
                g.closing = true;
                c.reconcile = false;
                self.begin_transition(frame, 0.0);
                return;
            }
            Some(g) if g.closing => return,
            Some(g) => {
                if g.planned_for == key && (frozen || !c.reconcile) {
                    return;
                }
                if frozen {
                    // A rung change during a live resize is absorbed by the slab.
                    g.shown.snap(key.0.min((h - geometry::DRAG_STRIP).max(0.0)));
                    g.planned_for = key;
                    c.reconcile = true;
                    return;
                }
            }
        }
        self.compartment.reconcile = false;
        let Some(plan) = self.compartment_plan() else { return };
        if let Some(g) = &mut self.compartment.grow {
            g.planned_for = key;
        }
        self.compartment.opened_top = plan.frame.y;
        self.begin_transition(plan.frame, plan.shown_h);
    }

    /// Springs the window toward `frame` while the compartment's share follows the real
    /// window height to `shown_to`.
    fn begin_transition(&mut self, frame: Rect, shown_to: f32) {
        let h = self.size.1;
        let top = self.origin.map_or(0.0, |o| o.y);
        let c = &mut self.compartment;
        let Some(g) = &mut c.grow else { return };
        let current = g.shown_at(h);
        if (frame.h - h).abs() < 0.5 {
            // The window keeps its height: only the split moves, on its own spring.
            g.moving = false;
            g.shown.snap(current);
            g.shown.set_target(shown_to);
        } else {
            g.moving = true;
            g.from_h = h;
            g.to_h = frame.h;
            g.shown_from = current;
            g.shown_to = shown_to;
        }
        if (frame.h - h).abs() < 0.5 && (frame.y - top).abs() < 0.5 {
            c.drive = None;
            return;
        }
        let d = c.drive.get_or_insert_with(|| Drive {
            y: Spring::new(SpringParams::STRUCTURE, top).with_precision(0.1),
            h: Spring::new(SpringParams::STRUCTURE, h).with_precision(0.1),
        });
        d.y.set_target(frame.y);
        d.h.set_target(frame.h);
        c.last_sent = None;
    }

    /// Steps the window frame and samples it at the predicted present time; steps under 1 px
    /// are skipped and the rest gets one exact request.
    fn drive_frame(&mut self, dt: f32) {
        let (now, reduced) = (self.now, self.reduced());
        let lead = self.present_lead as f32;
        let x = self.origin.map_or(0.0, |o| o.x);
        let (w, h) = self.size;
        let c = &mut self.compartment;
        let Some(d) = &mut c.drive else { return };
        d.y.step_with(dt, reduced);
        d.h.step_with(dt, reduced);
        let settled = d.y.is_settled() && d.h.is_settled();
        let (y, fh) = if settled {
            (d.y.target(), d.h.target())
        } else {
            let (mut y, mut fh) = (d.y, d.h);
            y.step_with(lead, reduced);
            fh.step_with(lead, reduced);
            (y.value(), fh.value())
        };
        let frame = Rect::new(x, y.round(), w, fh.round());
        let send = match c.last_sent {
            None => true,
            Some(l) => (l.y - frame.y).abs() >= 1.0 || (l.h - frame.h).abs() >= 1.0 || (settled && l != frame),
        };
        if send {
            self.frame_request = Some(frame);
            c.last_sent = Some(frame);
            c.requests.push((frame, now));
            if (frame.h - h).abs() > ECHO_SLOP && c.unanswered_since.is_none() {
                c.unanswered_since = Some(now);
            }
        }
        if settled {
            c.drive = None;
        }
    }

    /// Ends a window move once the window has the size it was driven to.
    fn finish_grow(&mut self) {
        let h = self.size.1;
        let c = &mut self.compartment;
        let Some(g) = &mut c.grow else { return };
        if g.moving && c.drive.is_none() && (h - g.to_h).abs() <= ECHO_SLOP {
            g.moving = false;
            g.shown.snap(g.shown_to);
        }
        if g.closing && !g.moving && g.shown.is_settled() && g.shown.value() <= 0.5 {
            c.grow = None;
            c.refused = false;
            c.normal_split = None;
            c.requests.clear();
            c.unanswered_since = None;
        }
    }

    /// The OS minimum: 360 × 200, or 360 × (slab floor + `H_c`) while an open compartment
    /// grows the window (never above the current height, which would resize it).
    fn sync_min_size(&mut self) {
        // On Windows even changing the minimum reissues a resize through winit.
        if self.mode.fixed_frame() {
            return;
        }
        let floor = self.slab_floor();
        let h = self.size.1;
        let c = &self.compartment;
        let min = match &c.grow {
            Some(g) if c.open && !g.moving && !g.closing => {
                let need = (floor + g.shown.target()).min(h).max(geometry::WINDOW_MIN.1);
                (geometry::WINDOW_MIN.0, need.round())
            }
            _ => geometry::WINDOW_MIN,
        };
        if min != c.min_sent {
            self.compartment.min_sent = min;
            self.actions.push(UiAction::SetMinInnerSize(min));
        }
    }

    /// The slab: the window minus the compartment.
    pub fn slab_rect(&self) -> Rect {
        Rect::new(0.0, 0.0, self.size.0, (self.size.1 - self.compartment_shown()).max(0.0))
    }

    /// File geometry, hover, labels and accessibility share this exact title-bar inset.
    pub fn content_rect(&self) -> Rect {
        let slab = self.slab_rect();
        let top = self.hit_params().strip_height().min(slab.h);
        Rect::new(slab.x, top, slab.w, slab.h - top)
    }

    /// The compartment's area below the 1 px divider, while it is (partly) open.
    pub fn compartment_rect(&self) -> Option<Rect> {
        let h = self.compartment_shown();
        (h > 0.0).then(|| Rect::new(0.0, self.size.1 - h, self.size.0, h))
    }

    pub fn cells(&self) -> &CellMirror {
        &self.mirror
    }

    pub fn cells_mut(&mut self) -> &mut CellMirror {
        &mut self.mirror
    }

    /// Generation and contents of the mosaic's file permutation.
    pub fn permutation(&self) -> (u64, &[u32]) {
        self.mosaic.permutation()
    }

    /// Read the current permutation while the software renderer drains dirty cell pages.
    pub fn raster_data(&mut self) -> (&mut CellMirror, (u64, &[u32])) {
        (&mut self.mirror, self.mosaic.permutation())
    }

    pub fn take_glyph_uploads(&mut self) -> Vec<crate::text::GlyphUpload> {
        self.text.take_uploads()
    }

    pub fn take_preview_uploads(&mut self) -> Vec<crate::preview::PreviewUpload> {
        self.previews.take_uploads()
    }

    pub fn preview_atlas_size(&self) -> u32 {
        self.previews.atlas_size()
    }

    pub fn has_previews(&self) -> bool {
        !self.previews.is_empty()
    }

    pub fn text_system(&mut self) -> &mut TextSystem {
        &mut self.text
    }

    pub fn take_actions(&mut self) -> Vec<UiAction> {
        std::mem::take(&mut self.actions)
    }

    pub fn focus(&self) -> Option<Focus> {
        self.focus
    }

    fn reduced(&self) -> bool {
        self.options.reduced_motion
    }

    fn file_count(&self) -> usize {
        self.mirror.len().max(self.tiles.len())
    }

    // ---------------------------------------------------------------------------------------
    // Input

    pub fn set_modifiers(&mut self, mods: Modifiers) {
        self.mods = mods;
    }

    /// Mouse (or pen) motion. Plain motion over a static slab renders nothing.
    pub fn pointer_moved(&mut self, p: Point) {
        self.pointer = Some(p);
        if self.loupe_pointer(p) {
            return;
        }
        self.slot.set_right(false);
        let (now, reduced) = (self.now, self.reduced());
        let params = self.hit_params();
        let next = chrome::hit_test(p, self.size, params);
        if self.hit != next
            && matches!(
                (self.hit, next),
                (Hit::Batch(_) | Hit::AddFiles | Hit::RemoveSelected | Hit::GroupToggle, _)
                    | (_, Hit::Batch(_) | Hit::AddFiles | Hit::RemoveSelected | Hit::GroupToggle)
            )
        {
            self.redraw = true;
        }
        self.hit = next;
        self.redraw |= self.chrome.set_hover(self.hit, self.pointer, params, now, reduced);
        let panel_cursor = self.panel_pointer(p);
        let cursor = match self.hit {
            Hit::Resize(d) if self.press.is_none() => CursorShape::Resize(d),
            _ => panel_cursor.unwrap_or(CursorShape::Default),
        };
        if cursor != self.cursor {
            self.cursor = cursor;
            self.actions.push(UiAction::SetCursor(cursor));
        }
        if let Some(press) = &mut self.press
            && !press.dragging
            && !press.in_panel
            && press.hit == Hit::Content
            && press.kind != PointerKind::Touch
            && press.at.distance(p) > press.kind.slop()
        {
            press.dragging = true;
            let (at, kind) = (press.at, press.kind);
            if self.tier == Tier::Idle {
                self.actions.push(UiAction::DragWindow);
            } else if let Some(scope) = self.scope_at(at, kind == PointerKind::Touch) {
                self.export(scope);
            }
        }
        self.hover_content(Some(p));
    }

    /// Hover over the slab at `p` (the lens, the hovered tile or square); `None` leaves it.
    fn hover_content(&mut self, p: Option<Point>) {
        let (now, reduced) = (self.now, self.reduced());
        let slab = self.content_rect();
        let params = self.hit_params();
        let p = p.filter(|&p| slab.contains(p) && chrome::hit_test(p, self.size, params) == Hit::Content);
        let before = self.hover_key();
        self.redraw |= self.idle.pointer(p, now, reduced);
        let hovered_group = p.and_then(|pt| self.group_bar.iter().find(|(_, r)| r.contains(pt)).map(|&(g, _)| g));
        let group_hover_changed = hovered_group != self.hovered_group_chip;
        self.hovered_group_chip = hovered_group;
        let mut hovered = None;
        if let Some(p) = p
            && hovered_group.is_none()
            && let Arrangement::Tiles(spec) = self.arrangement
        {
            let (x, y) = (f64::from(p.x * self.scale), f64::from(p.y * self.scale));
            hovered = tile_at(&spec, self.grid_area, x, y).map(|i| i as usize).filter(|&i| i < self.tiles.len());
        }
        self.set_hovered_tile(hovered);
        if self.shows_mosaic() || p.is_none() {
            self.mosaic.set_pointer(p, self.scale, now, reduced);
        }
        self.redraw |= group_hover_changed || self.hover_key() != before;
    }

    fn set_hovered_tile(&mut self, hovered: Option<usize>) {
        if hovered != self.hovered_tile {
            if let Some(i) = self.hovered_tile {
                self.hover_left = Some((i, self.now));
            }
            if hovered.is_some() {
                self.hover_left = None;
            }
            self.hovered_tile = hovered;
        }
    }

    /// The mosaic draws the files: N > 100, or the compact fallback of a small slab.
    fn shows_mosaic(&self) -> bool {
        matches!(self.arrangement, Arrangement::Mosaic | Arrangement::Compact)
    }

    /// What the pointer highlights: the hovered tile, or the hovered mosaic square.
    fn hover_key(&self) -> (Option<usize>, Option<(usize, u32)>) {
        (self.hovered_tile, self.mosaic.hovered().map(|h| (h.band, h.rank)))
    }

    /// True once after pointer input changed what is drawn without starting an animation
    /// (animations report through [`Ui::needs_frame`]). Plain pointer motion over a static
    /// slab therefore renders nothing.
    pub fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.redraw)
    }

    pub fn pointer_left(&mut self) {
        self.pointer = None;
        self.chrome.set_gear_pressed(false);
        self.hovered_group_chip = None;
        self.redraw |= matches!(self.hit, Hit::Batch(_) | Hit::AddFiles | Hit::RemoveSelected | Hit::GroupToggle);
        self.hit = Hit::Outside;
        if self.press.is_none_or(|p| !p.in_panel) {
            self.panel.pointer_left();
            self.redraw |= self.panel.take_redraw();
        }
        let (now, reduced) = (self.now, self.reduced());
        self.redraw |= self.chrome.set_hover(Hit::Outside, None, self.hit_params(), now, reduced);
        self.hover_content(None);
    }

    /// Primary mouse button pressed or released at the last pointer position.
    pub fn primary_button(&mut self, pressed: bool) {
        let Some(p) = self.pointer else {
            if !pressed {
                self.press = None;
                self.export_job = None;
            }
            return;
        };
        if pressed { self.press_at(p, PointerKind::Mouse) } else { self.release_at(p) }
    }

    /// Right-click selects a file directly, including a single-file square in a group.
    pub fn secondary_button(&mut self, pressed: bool) {
        let Some(p) = self.pointer.filter(|_| pressed) else { return };
        match chrome::hit_test(p, self.size, self.hit_params()) {
            Hit::DragStrip => self.actions.push(UiAction::ShowWindowMenu(p)),
            Hit::Content if self.content_rect().contains(p) => {
                if let Some(Scope::File(i)) = self.scope_at(p, true) {
                    self.open_scope(Scope::File(i));
                }
            }
            _ => {}
        }
    }

    /// A pointer went down: `id` is the contact (0 for the mouse), `p` logical window px.
    /// Mouse and pen press like a mouse; touch goes through the gesture recogniser.
    pub fn pointer_down(&mut self, id: u64, kind: PointerKind, p: Point) {
        if kind == PointerKind::Touch {
            let mut out = Vec::new();
            self.gestures.down(id, p, self.now, &mut out);
            self.apply_gestures(out);
            self.touch_loupe();
        } else {
            self.pointer_moved(p);
            self.press_at(p, kind);
        }
    }

    /// A pointer moved (pen hover arrives as moves with no contact).
    pub fn pointer_move(&mut self, id: u64, kind: PointerKind, p: Point) {
        if kind == PointerKind::Touch {
            let mut out = Vec::new();
            self.gestures.moved(id, p, &mut out);
            self.apply_gestures(out);
        } else {
            self.pointer_moved(p);
        }
    }

    pub fn pointer_up(&mut self, id: u64, kind: PointerKind, p: Point) {
        if kind == PointerKind::Touch {
            let mut out = Vec::new();
            self.gestures.up(id, p, &mut out);
            self.apply_gestures(out);
            self.touch_loupe();
        } else {
            self.pointer_moved(p);
            self.release_at(p);
        }
    }

    /// The OS took the contact away (palm rejection, a system gesture): nothing commits.
    pub fn pointer_cancel(&mut self, id: u64, kind: PointerKind) {
        self.export_job = None;
        if kind == PointerKind::Touch {
            let mut out = Vec::new();
            self.gestures.cancel(id, &mut out);
            self.apply_gestures(out);
            self.touch_loupe();
        } else {
            self.press = None;
            self.chrome.set_pressed(None);
            self.panel.cancel_press();
        }
    }

    /// The compartment-relative point of `p`, while the compartment shows.
    fn in_compartment(&self, p: Point) -> Option<Point> {
        let c = self.compartment_rect()?;
        Some(Point::new(p.x, p.y - c.y))
    }

    /// Pointer motion over the compartment (or scrubbing from it): the cursor it wants.
    fn panel_pointer(&mut self, p: Point) -> Option<CursorShape> {
        let pressed = self.press.is_some_and(|pr| pr.in_panel);
        let inside = self.hit == Hit::Content && self.compartment_rect().is_some_and(|c| c.contains(p));
        let local = self.in_compartment(p).filter(|_| inside || pressed);
        let cursor = match local {
            Some(local) => Some(self.panel.pointer_moved(local, &mut *self.backend)),
            None => {
                self.panel.pointer_left();
                None
            }
        };
        self.redraw |= self.panel.take_redraw();
        cursor
    }

    fn press_at(&mut self, p: Point, kind: PointerKind) {
        self.export_job = None;
        let now = self.now;
        self.vote_posture(kind);
        self.focus_visible = false;
        let hit = chrome::hit_test(p, self.size, self.hit_params());
        match hit {
            Hit::Resize(d) => self.actions.push(UiAction::Resize(d)),
            Hit::Control(c) => self.chrome.set_pressed(Some(c)),
            Hit::Gear => {
                self.chrome.set_gear_pressed(true);
                self.redraw = true;
            }
            Hit::Batch(_) | Hit::AddFiles | Hit::RemoveSelected | Hit::GroupToggle => self.redraw = true,
            Hit::DragStrip => {
                let double = self.last_click.is_some_and(|(t, at)| {
                    now - t < self.double_click && at.distance(p) <= self.double_click_slop.max(kind.slop())
                });
                if double && self.strip_action != StripAction::None {
                    self.last_click = None;
                    self.actions.push(match self.strip_action {
                        StripAction::Minimize => UiAction::Minimize,
                        StripAction::Menu => UiAction::ShowWindowMenu(p),
                        StripAction::Zoom | StripAction::None => UiAction::ToggleMaximize,
                    });
                } else {
                    self.last_click = Some((now, p));
                    self.actions.push(UiAction::DragWindow);
                }
            }
            Hit::Content if self.compartment_rect().is_some_and(|c| c.contains(p)) => {
                let local = self.in_compartment(p).unwrap_or(p);
                let stop = self.panel.press(local, kind, &mut *self.backend);
                match stop {
                    Some(s) => self.focus = Some(Focus::Panel(s)),
                    None if matches!(self.focus, Some(Focus::Panel(_))) => self.focus = None,
                    None => {}
                }
                self.a11y_dirty = true;
                self.redraw |= self.panel.take_redraw();
                self.press = Some(Press { at: p, hit, kind, dragging: false, in_panel: true });
                return;
            }
            Hit::Content if kind != PointerKind::Touch => {
                if let Some(i) = self.hovered_tile {
                    self.focus = Some(Focus::Tile(i));
                    self.a11y_dirty = true;
                }
            }
            Hit::Content | Hit::Outside => {}
        }
        self.press = Some(Press { at: p, hit, kind, dragging: false, in_panel: false });
    }

    fn release_at(&mut self, p: Point) {
        self.export_job = None;
        let Some(press) = self.press.take() else { return };
        self.chrome.set_pressed(None);
        self.chrome.set_gear_pressed(false);
        if press.in_panel {
            match self.in_compartment(p) {
                Some(local) => self.panel.release(local, &mut *self.backend, self.now),
                None => self.panel.cancel_press(),
            }
            self.redraw |= self.panel.take_redraw();
            return;
        }
        let release_hit = chrome::hit_test(p, self.size, self.hit_params());
        match (press.hit, release_hit) {
            (Hit::Control(a), Hit::Control(b)) if a == b => self.activate(Focus::Control(a)),
            (Hit::Gear, Hit::Gear) => self.activate(Focus::Gear),
            (Hit::AddFiles, Hit::AddFiles) => self.activate(Focus::AddFiles),
            (Hit::GroupToggle, Hit::GroupToggle) => self.activate(Focus::GroupToggle),
            (Hit::RemoveSelected, Hit::RemoveSelected) => self.activate(Focus::RemoveSelected),
            (Hit::Batch(a), Hit::Batch(b)) if a == b => self.activate(Focus::Batch(a)),
            (Hit::Content, Hit::Content) if !press.dragging => self.click_slab(p, press.kind),
            _ => {}
        }
    }

    /// In the idle view a click opens the picker or closes settings. During a session
    /// the bottom edge opens the filter, a file or group opens its settings, and a
    /// click on the dimmed area closes them.
    fn click_slab(&mut self, p: Point, kind: PointerKind) {
        if !self.content_rect().contains(p) {
            return;
        }
        if self.tier == Tier::Idle {
            if self.panel.is_open() {
                self.close_panel();
            } else if !self.dismiss_unsupported() {
                self.activate(Focus::Slab);
            }
            return;
        }
        if self.in_filter_zone(p, kind) {
            self.open_filter(false);
            return;
        }
        if let Some(&(g, _)) = self.group_bar.iter().find(|(_, r)| r.contains(p)) {
            self.select_group_tiles(g);
            return;
        }
        if (self.mods.shift || self.mods.command())
            && let Arrangement::Tiles(spec) = self.arrangement
            && let Some(slot) = tile_at(&spec, self.grid_area, f64::from(p.x * self.scale), f64::from(p.y * self.scale))
                .map(|i| i as usize)
                .filter(|&i| i < self.tiles.len())
        {
            let index = self.tiles[slot].index;
            if self.mods.shift {
                let anchor_idx = self.selection_anchor.or_else(|| match self.panel.scope() {
                    Some(Scope::File(f)) => Some(*f),
                    _ => self.selected.iter().next().copied(),
                });
                let anchor_slot =
                    anchor_idx.and_then(|id| self.tiles.iter().position(|t| t.index == id)).unwrap_or(slot);
                if self.selection_anchor.is_none() {
                    self.selection_anchor = Some(self.tiles[anchor_slot].index);
                }
                if !self.mods.command() {
                    self.selected.clear();
                }
                let (lo, hi) = if anchor_slot <= slot { (anchor_slot, slot) } else { (slot, anchor_slot) };
                for k in lo..=hi {
                    self.selected.insert(self.tiles[k].index);
                }
            } else {
                if self.selected.is_empty()
                    && let Some(Scope::File(cur)) = self.panel.scope()
                    && *cur != index
                {
                    self.selected.insert(*cur);
                }
                if !self.selected.remove(&index) {
                    self.selected.insert(index);
                }
                self.selection_anchor = Some(index);
            }
            self.sync_selection_panel();
            self.redraw = true;
            self.a11y_dirty = true;
            return;
        }
        let selection = self.panel.selection();
        let lit = |scope: &Scope, panel: &panel::Panel| match scope {
            Scope::SessionGroup(g) => selection.group == Some(*g),
            Scope::File(f) => {
                selection.file == Some(*f)
                    || selection.files.binary_search(f).is_ok()
                    || selection.codec.as_deref().is_some_and(|c| panel.codec_files(c).binary_search(f).is_ok())
            }
            _ => false,
        };
        match self.scope_at(p, kind == PointerKind::Touch) {
            Some(scope) if self.panel.scope() == Some(&scope) => {}
            Some(scope) if !selection.dims || lit(&scope, &self.panel) => {
                if let Scope::File(i) = &scope {
                    self.selected.clear();
                    self.selected.insert(*i);
                    self.selection_anchor = Some(*i);
                } else if !matches!(scope, Scope::Selection { .. }) {
                    self.selected.clear();
                    self.selection_anchor = None;
                }
                self.open_scope(scope);
            }
            _ if self.panel.is_open() && selection.dims => self.close_panel(),
            Some(scope) => {
                if let Scope::File(i) = &scope {
                    self.selected.clear();
                    self.selected.insert(*i);
                    self.selection_anchor = Some(*i);
                } else if !matches!(scope, Scope::Selection { .. }) {
                    self.selected.clear();
                    self.selection_anchor = None;
                }
                self.open_scope(scope);
            }
            None => {}
        }
    }

    /// The scope a click at `p` selects: a tile's file; in the mosaic, a band's group (the
    /// merged Other band: the whole session), or a square's file where squares hold one file
    /// (MICRO_MOSAIC, touch or a secondary click on any mosaic).
    fn scope_at(&mut self, p: Point, prefer_file: bool) -> Option<Scope> {
        if let Arrangement::Tiles(spec) = self.arrangement {
            let (x, y) = (f64::from(p.x * self.scale), f64::from(p.y * self.scale));
            let i = tile_at(&spec, self.grid_area, x, y)? as usize;
            return self.tiles.get(i).map(|t| Scope::File(t.index));
        }
        if !self.shows_mosaic() {
            return None;
        }
        self.mosaic.set_pointer(Some(p), self.scale, self.now, self.reduced());
        let square_file = self.mosaic.hovered().filter(|h| h.files.len() == 1).map(|h| h.files[0]);
        let per_square = self.tier != Tier::Grouped || prefer_file;
        if per_square && let Some(f) = square_file {
            return Some(Scope::File(f));
        }
        let (_, group) = self.mosaic.band_at_point(p, self.scale)?;
        Some(band_scope(group))
    }

    /// The bottom-edge filter zone: `[H − 12, H − 6)` above the resize band, touch
    /// `[H − 24, H − 12)`, `[H − 6, H)` maximized or full screen; only while the compartment
    /// is closed (open, it covers that edge).
    fn in_filter_zone(&self, p: Point, kind: PointerKind) -> bool {
        if self.panel.is_open() || self.file_count() == 0 {
            return false;
        }
        let h = self.size.1;
        let (from, to) = if self.mode.fixed_frame() {
            (h - 6.0, h)
        } else if kind == PointerKind::Touch || self.touch {
            (h - 24.0, h - 12.0)
        } else {
            (h - 12.0, h - 6.0)
        };
        p.y >= from && p.y < to
    }

    pub(crate) fn open_scope(&mut self, scope: Scope) {
        if !self.panel.finish_edit(&mut *self.backend) {
            return;
        }
        self.panel.open_scope(scope, self.now);
        self.a11y_dirty = true;
    }

    /// Opens the filter row and focuses its input (`Ctrl/⌘+K`, `Ctrl/⌘+F`, the bottom edge).
    fn open_filter(&mut self, keyboard: bool) -> bool {
        if self.file_count() == 0 {
            return false;
        }
        if !self.panel.finish_edit(&mut *self.backend) {
            return false;
        }
        self.panel.open_filter(&*self.backend, self.now);
        self.focus = Some(Focus::Panel(panel::Stop::Input));
        self.focus_visible = keyboard;
        self.a11y_dirty = true;
        self.a11y_urgent = true;
        true
    }

    /// The gear and `Ctrl/⌘+,`: GLOBAL DEFAULTS opens, or closes when it is what shows.
    fn toggle_global(&mut self) {
        if self.panel.is_global() {
            self.close_panel();
        } else {
            if !self.panel.finish_edit(&mut *self.backend) {
                return;
            }
            self.panel.open_global(self.now);
            self.a11y_dirty = true;
        }
    }

    fn close_panel(&mut self) {
        if !self.panel.finish_edit(&mut *self.backend) {
            return;
        }
        self.panel.close();
        self.selected.clear();
        self.selection_anchor = None;
        if matches!(self.focus, Some(Focus::Panel(_))) {
            self.focus = self.focus_visible.then_some(Focus::Gear);
        } else if !self.focus_visible && matches!(self.focus, Some(Focus::Tile(_))) {
            self.focus = None;
        }
        self.a11y_dirty = true;
    }

    /// The focused compartment stop.
    fn panel_focus(&self) -> Option<panel::Stop> {
        match self.focus {
            Some(Focus::Panel(s)) => Some(s),
            _ => None,
        }
    }

    fn apply_gestures(&mut self, out: Vec<gesture::Gesture>) {
        use gesture::Gesture;
        for g in out {
            match g {
                Gesture::Down(p) => self.press_at(p, PointerKind::Touch),
                Gesture::Tap(p) => {
                    let pressed = self.press.map(|p| (p.hit, p.in_panel));
                    if pressed == Some((Hit::Content, false)) {
                        self.press = None;
                        self.tap_content(p);
                    } else {
                        self.release_at(p);
                    }
                }
                Gesture::ScrubStart(p) | Gesture::ScrubMove(p) | Gesture::LongPress(p) => match self.press {
                    Some(press) if press.in_panel => {
                        if let Some(local) = self.in_compartment(p) {
                            self.panel.pointer_moved(local, &mut *self.backend);
                            self.redraw |= self.panel.take_redraw();
                        }
                    }
                    Some(press) if press.hit == Hit::Content => {
                        if !self.loupe_pointer(p) {
                            self.touch_hover(p);
                            if matches!(g, Gesture::LongPress(_)) && !self.shows_mosaic() {
                                self.open_loupe(true);
                            }
                        }
                    }
                    Some(press)
                        if matches!(
                            press.hit,
                            Hit::Control(_)
                                | Hit::Gear
                                | Hit::AddFiles
                                | Hit::GroupToggle
                                | Hit::RemoveSelected
                                | Hit::Batch(_)
                        ) =>
                    {
                        // Sliding off a dot or toolbar button cancels it.
                        if chrome::hit_test(p, self.size, self.hit_params()) != press.hit {
                            self.press = None;
                            self.chrome.set_pressed(None);
                            self.chrome.set_gear_pressed(false);
                        }
                    }
                    _ => {}
                },
                Gesture::ScrubEnd(p) if self.press.is_some_and(|p| p.in_panel) => self.release_at(p),
                Gesture::ScrubEnd(_) | Gesture::Cancel => {
                    self.panel.cancel_press();
                    let scrubbing = self.press.is_some_and(|p| p.hit == Hit::Content && !p.in_panel);
                    self.press = None;
                    self.chrome.set_pressed(None);
                    if scrubbing {
                        self.pointer = None;
                        self.hover_content(None);
                    }
                }
                Gesture::Pinch { scale, centroid } => self.pinch_loupe(scale, centroid),
            }
        }
    }

    /// A finger scrubbing the slab: hover follows it, and the hover label moves bottom-right
    /// while the finger is within 120 of its baseline.
    fn touch_hover(&mut self, p: Point) {
        self.pointer = Some(p);
        let baseline = self.slab_rect().bottom() - self.labels.baseline;
        self.slot.set_right((p.y - baseline).abs() <= SCRUB_LABEL_REACH);
        self.hover_content(Some(p));
    }

    /// A tap on the slab: IDLE opens the picker; a tile or square is selected (its label
    /// shows) and opens its scope.
    fn tap_content(&mut self, p: Point) {
        if self.tier != Tier::Idle {
            self.touch_hover(p);
            if let Some(i) = self.hovered_tile {
                self.focus = Some(Focus::Tile(i));
                self.a11y_dirty = true;
            }
        }
        self.click_slab(p, PointerKind::Touch);
    }

    fn activate(&mut self, target: Focus) {
        match target {
            Focus::Control(Control::Close) => self.actions.push(UiAction::Close),
            Focus::Control(Control::Minimize) => self.actions.push(UiAction::Minimize),
            Focus::Control(Control::Zoom) => {
                // macOS: the green light enters full screen (⌥ zooms); full screen exits everywhere.
                let fullscreen = self.mode == WindowMode::FullScreen || (cfg!(target_os = "macos") && !self.mods.alt);
                self.actions.push(if fullscreen { UiAction::ToggleFullscreen } else { UiAction::ToggleMaximize });
            }
            Focus::Gear => self.toggle_global(),
            Focus::GroupToggle => self.toggle_grouped_tiles(),
            Focus::RemoveSelected => {
                let indices = self.selected_files();
                if !indices.is_empty() {
                    self.remove_files(&indices);
                }
            }
            Focus::Batch(action) => self.run_action(action, None),
            Focus::Slab | Focus::AddFiles => self.command(Command::Open),
            Focus::Panel(stop) => {
                let target = match stop {
                    panel::Stop::Reset => Some(panel::Target::Reset),
                    panel::Stop::CombinePdf => Some(panel::Target::CombinePdf),
                    panel::Stop::Apply => Some(panel::Target::Apply),
                    panel::Stop::Discard => Some(panel::Target::Discard),
                    panel::Stop::Param(p) => Some(panel::Target::Value(p)),
                    panel::Stop::About(i) => Some(panel::Target::About(i)),
                    panel::Stop::Tool(tool) => Some(panel::Target::Tool(tool)),
                    panel::Stop::Result(action) => Some(panel::Target::Result(action)),
                    panel::Stop::ResultMore => Some(panel::Target::ResultMore),
                    panel::Stop::FileTab(tab) => Some(panel::Target::FileTab(tab)),
                    panel::Stop::PlayTrim => Some(panel::Target::PlayTrim),
                    panel::Stop::Resolution(i) => Some(panel::Target::Resolution(i)),
                    panel::Stop::CopyError => Some(panel::Target::CopyError),
                    panel::Stop::More => Some(panel::Target::More),
                    panel::Stop::Input | panel::Stop::Chips | panel::Stop::Tabs => None,
                };
                if let Some(t) = target {
                    self.panel.activate(t, &mut *self.backend, self.now);
                    self.redraw |= self.panel.take_redraw();
                }
            }
            Focus::Tile(i) => {
                if let Some(path) = self.tiles.get(i).and_then(|t| self.result_path(t.index, true)) {
                    self.actions.push(UiAction::Reveal(path));
                }
            }
        }
    }

    fn focus_order(&self) -> Vec<Focus> {
        let mut order: Vec<Focus> = Control::ALL.iter().map(|&c| Focus::Control(c)).collect();
        order.push(Focus::Gear);
        order.extend(chrome::toolbar_targets(self.size, self.hit_params()).into_iter().map(|(item, _)| match item {
            chrome::ToolbarItem::AddFiles => Focus::AddFiles,
            chrome::ToolbarItem::Batch(a) => Focus::Batch(a),
            chrome::ToolbarItem::RemoveSelected => Focus::RemoveSelected,
            chrome::ToolbarItem::GroupToggle => Focus::GroupToggle,
        }));
        // The compartment the gear opened comes next.
        order.extend(self.panel.stops().into_iter().map(Focus::Panel));
        if self.tier == Tier::Idle {
            order.push(Focus::Slab);
        } else if matches!(self.arrangement, Arrangement::Tiles(_)) {
            order.extend((0..self.tiles.len()).map(Focus::Tile));
        }
        order
    }

    /// A command from a key or a native menu.
    pub fn command(&mut self, command: Command) {
        match command {
            Command::Open => self.actions.push(UiAction::OpenPicker),
            Command::Settings => self.toggle_global(),
            Command::Paste => {
                if self.paste_job.is_none() {
                    self.actions.push(UiAction::Paste);
                }
            }
            Command::Undo => {
                let result = self.backend.undo();
                self.report(result);
            }
            Command::Redo => {
                let result = self.backend.redo();
                self.report(result);
            }
            Command::Close => self.actions.push(UiAction::Close),
            Command::ToggleFullscreen => self.actions.push(UiAction::ToggleFullscreen),
            Command::TextBigger => self.zoom_text(1),
            Command::TextSmaller => self.zoom_text(-1),
            Command::TextReset => self.zoom_text(0),
        }
    }

    /// Returns true when the key was handled. Shortcuts arrive as the logical key when it is
    /// ASCII, else as the physical key (the window layer decides). OS window keys never reach
    /// here unhandled: anything with the OS modifier alone is left alone.
    pub fn key(&mut self, key: Key, pressed: bool) -> bool {
        if self.loupe_key(key, pressed) {
            return true;
        }
        if !pressed {
            return false;
        }
        let cmd = self.mods.command();
        let held = self.mods.alt || self.mods.ctrl || self.mods.logo;
        let mac = cfg!(target_os = "macos");
        if self.panel.is_open() && self.panel.key(key, self.mods, self.panel_focus(), &mut *self.backend, self.now) {
            self.redraw |= self.panel.take_redraw();
            self.a11y_dirty = true;
            return true;
        }
        match key {
            Key::Char(c) if self.text_field.is_some() && !cmd && !c.is_control() => return false,
            Key::Char('o' | 'O') if cmd => self.command(Command::Open),
            Key::Char('w' | 'W') if cmd => self.command(Command::Close),
            Key::Char('v' | 'V') if cmd && !self.mods.alt => self.command(Command::Paste),
            Key::Enter if cmd && !self.mods.alt && self.text_field.is_none() => {
                let Some(i) = self.result_file() else { return false };
                self.result_action(i, ResultAction::Open);
            }
            Key::Char('c' | 'C') if cmd && self.mods.shift && !self.mods.alt && self.text_field.is_none() => {
                let Some(i) = self.result_file() else { return false };
                self.result_action(i, ResultAction::CopyPath);
            }
            Key::Char('c' | 'C')
                if cmd && !self.mods.alt && self.text_field.is_none() && self.panel.error_text().is_some() =>
            {
                self.panel.activate(panel::Target::CopyError, &mut *self.backend, self.now);
            }
            Key::Enter if self.mods.shift && !held && self.text_field.is_none() => {
                let Some(i) = self.result_file() else { return false };
                self.open_scope(Scope::File(i));
            }
            Key::Char(',') if cmd => self.command(Command::Settings),
            Key::Char('z' | 'Z') if cmd => self.command(if self.mods.shift { Command::Redo } else { Command::Undo }),
            Key::Char('=' | '+') if cmd => self.command(Command::TextBigger),
            Key::Char('-' | '\u{2212}' | '_') if cmd => self.command(Command::TextSmaller),
            Key::Char('0') if cmd => self.command(Command::TextReset),
            Key::Char('f' | 'F') if mac && self.mods.ctrl && self.mods.logo => self.command(Command::ToggleFullscreen),
            // The filter row.
            Key::Char('k' | 'K' | 'f' | 'F') if cmd && !self.mods.alt => return self.open_filter(true),
            // The whole session's settings (SESSION · ALL).
            Key::Char('a' | 'A') if cmd && self.text_field.is_none() => {
                if self.file_count() == 0 {
                    return false;
                }
                self.open_scope(Scope::SessionAll);
            }
            Key::F11 if !mac && !held => self.command(Command::ToggleFullscreen),
            Key::Tab if !self.mods.alt && !self.mods.logo && !self.mods.ctrl => {
                let order = self.focus_order();
                if order.is_empty() {
                    return false;
                }
                let current = self.focus.and_then(|f| order.iter().position(|&o| o == f));
                let next = match (current, self.mods.shift) {
                    (None, false) => 0,
                    (None, true) => order.len() - 1,
                    (Some(i), false) => (i + 1) % order.len(),
                    (Some(i), true) => (i + order.len() - 1) % order.len(),
                };
                self.focus = Some(order[next]);
                self.focus_visible = true;
                self.a11y_dirty = true;
                self.a11y_urgent = true;
            }
            Key::Enter if !held => {
                let Some(f) = self.focus else { return false };
                self.activate(f);
            }
            Key::Space if !held && self.text_field.is_none() && self.open_loupe(false) => {}
            Key::Space if !held => match self.focus {
                Some(
                    f @ (Focus::Control(_)
                    | Focus::Gear
                    | Focus::AddFiles
                    | Focus::GroupToggle
                    | Focus::RemoveSelected
                    | Focus::Slab
                    | Focus::Batch(_)),
                ) => self.activate(f),
                _ => return false,
            },
            // The Esc chain: an edit, a filter selection, the compartment, the
            // focused selection, full screen.
            Key::Escape => {
                if self.panel.escape(self.now) {
                    self.redraw |= self.panel.take_redraw();
                } else if self.panel.is_open() {
                    self.close_panel();
                } else if self.dismiss_unsupported() {
                    return true;
                } else if !self.selected.is_empty() {
                    self.selected.clear();
                    self.selection_anchor = None;
                    self.redraw = true;
                    self.a11y_dirty = true;
                } else if self.focus.is_some() {
                    self.focus = None;
                    self.a11y_dirty = true;
                } else if self.mode == WindowMode::FullScreen {
                    self.actions.push(UiAction::ToggleFullscreen);
                } else {
                    return false;
                }
            }
            Key::Left | Key::Right | Key::Up | Key::Down if held => return false,
            Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End => {
                let n = self.tiles.len();
                let Arrangement::Tiles(spec) = self.arrangement else { return false };
                if n == 0 || matches!(self.focus, Some(Focus::Panel(_))) {
                    return false;
                }
                // With a tile's FILE scope open, the arrows move that selection.
                let selected = match self.panel.scope() {
                    Some(Scope::File(f)) => self.tiles.iter().position(|t| t.index == *f),
                    _ => None,
                };
                let cur = match (self.focus, selected) {
                    (Some(Focus::Tile(i)), _) => i,
                    (_, Some(i)) => i,
                    _ => {
                        self.focus = Some(Focus::Tile(0));
                        self.focus_visible = true;
                        self.a11y_dirty = true;
                        return true;
                    }
                };
                if self.mods.shift {
                    if self.selection_anchor.is_none() {
                        self.selection_anchor = Some(self.tiles[cur].index);
                    }
                    self.selected.insert(self.tiles[cur].index);
                }
                let step = |dir| neighbor(&spec, cur as u32, dir) as usize;
                let next = match key {
                    Key::Left => step(NavDir::Left),
                    Key::Right => step(NavDir::Right),
                    Key::Up => step(NavDir::Up),
                    Key::Down => step(NavDir::Down),
                    Key::Home => 0,
                    _ => n - 1,
                };
                let next = next.min(n - 1);
                self.focus = Some(Focus::Tile(next));
                self.focus_visible = true;
                self.a11y_dirty = true;
                if self.mods.shift {
                    let anchor_slot = self
                        .selection_anchor
                        .and_then(|id| self.tiles.iter().position(|t| t.index == id))
                        .unwrap_or(cur);
                    let (lo, hi) = if anchor_slot <= next { (anchor_slot, next) } else { (next, anchor_slot) };
                    self.selected = (lo..=hi).map(|k| self.tiles[k].index).collect();
                    self.sync_selection_panel();
                } else if selected == Some(cur) && next != cur {
                    let id = self.tiles[next].index;
                    self.selected.clear();
                    self.selected.insert(id);
                    self.selection_anchor = Some(id);
                    self.open_scope(Scope::File(id));
                }
            }
            Key::Delete | Key::Backspace if self.text_field.is_none() => {
                let indices = self.selected_files();
                if indices.is_empty() {
                    return false;
                }
                self.remove_files(&indices);
            }
            _ => return false,
        }
        true
    }

    /// The focused text field: the window turns IME on and places its candidate window at
    /// the caret; touch keyboards switch to numbers for numeric fields.
    fn set_text_field(&mut self, field: Option<TextField>) {
        if field.is_some() != self.text_field.is_some() {
            self.a11y_urgent = true;
        }
        self.text_field = field;
    }

    pub fn text_field(&self) -> Option<TextField> {
        self.text_field
    }

    /// Committed text (`Ime::Commit` or a key's text) for the focused field.
    pub fn text_input(&mut self, text: &str) {
        if self.text_field.is_some() {
            self.panel.text_input(text, self.panel_focus());
            self.redraw |= self.panel.take_redraw();
            self.a11y_dirty = true;
        }
    }

    /// True once after something moved that assistive tools track (resize, DPI, mode,
    /// compartment, focus): the window layer then updates AccessKit in this frame instead of
    /// waiting for the tree throttle.
    pub fn take_a11y_urgent(&mut self) -> bool {
        std::mem::take(&mut self.a11y_urgent)
    }

    fn report(&mut self, result: Result<(), BackendError>) {
        match result {
            Ok(()) => {}
            Err(BackendError::NotConnected) if !self.options.show_backend_status => {
                tracing::warn!("engine not connected");
            }
            Err(err) => {
                let text = match err {
                    BackendError::NotConnected => "Engine not connected".to_owned(),
                    other => {
                        let s = other.to_string();
                        let mut c = s.chars();
                        c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
                    }
                };
                self.show_notice(text);
            }
        }
    }

    /// A message from the window layer (a document or page that would not open).
    pub fn notify(&mut self, text: String) {
        self.show_notice(text);
    }

    /// The clipboard write `UiAction::CopyText` asked for finished; a failure takes `Copied`
    /// back and says why.
    pub fn copy_result(&mut self, result: Result<(), String>) {
        let feedback = self.copy_feedback.take();
        if let Err(why) = result {
            self.panel.copy_failed();
            self.show_notice(format!("Cannot copy: {why}"));
        } else if let Some(message) = feedback {
            self.show_notice(message.into());
        }
    }

    /// What draws the frames, for the About version line (`GPU` adapter, or `CPU`).
    pub fn set_renderer_name(&mut self, name: String) {
        self.panel.set_renderer(name);
    }

    fn show_notice(&mut self, text: String) {
        let (now, reduced) = (self.now, self.reduced());
        let mut fade = Fade::new(0.0);
        fade.set(1.0, now, reduced);
        self.notice_seq += 1;
        self.notice = Some(Notice { text, fade, until: now + NOTICE_DURATION, seq: self.notice_seq });
        self.a11y_dirty = true;
    }

    fn show_unsupported(&mut self, count: u64) {
        let idle = self.file_count() == 0;
        let text = match (idle, count) {
            (true, 1) => "Unsupported file type".to_owned(),
            (true, n) => format!("{n} unsupported files"),
            (false, 1) => "Skipped 1 unsupported file".to_owned(),
            (false, n) => format!("Skipped {n} unsupported files"),
        };
        self.awaiting_files = None;
        if idle {
            // A drop starts the collapse before the engine can reject it. Restore the
            // field immediately, without waiting for the no-files timeout.
            self.idle.set_visible(true, self.now, self.reduced());
            self.idle.skip_intro(self.now);
        }
        self.unsupported = Some(Unsupported { text, until: (!idle).then_some(self.now + 5.0) });
        self.a11y_dirty = true;
        self.redraw = true;
    }

    fn dismiss_unsupported(&mut self) -> bool {
        let dismissed = self.unsupported.take().is_some();
        self.a11y_dirty |= dismissed;
        self.redraw |= dismissed;
        dismissed
    }

    // ---------------------------------------------------------------------------------------
    // Drag and drop

    /// The OS reports one hovered item (winit delivers one event per path).
    pub fn drag_hovered(&mut self, path: PathBuf) {
        let (now, reduced) = (self.now, self.reduced());
        if self.drag_paths.is_empty() {
            self.idle.reset_drag_summary();
            self.idle.set_drag(true, now, reduced);
            self.chrome.set_rim(true, now, reduced);
            if self.tier != Tier::Idle {
                self.drag_dim.set(DIMMED_CANVAS_OPACITY, now, reduced);
            }
        }
        self.drag_paths.push(path);
        self.drag_dirty = true;
    }

    pub fn drag_cancelled(&mut self) {
        let (now, reduced) = (self.now, self.reduced());
        self.drag_paths.clear();
        self.drag = None;
        self.idle.set_drag(false, now, reduced);
        self.chrome.set_rim(false, now, reduced);
        self.drag_dim.set(1.0, now, reduced);
    }

    /// One dropped item; drops are coalesced until [`Ui::flush_input`].
    pub fn file_dropped(&mut self, path: PathBuf) {
        let (now, reduced) = (self.now, self.reduced());
        if self.pending_drop.is_empty() {
            self.chrome.set_rim(false, now, reduced);
            self.idle.set_drag(false, now, reduced);
            self.drag_dim.set(1.0, now, reduced);
            if self.tier == Tier::Idle {
                self.idle.collapse(now);
            }
        }
        self.pending_drop.push(path);
        self.drag_paths.clear();
        self.drag = None;
    }

    /// Paths chosen in the native picker.
    pub fn picked_pdfs(&mut self, paths: Vec<PathBuf>) {
        self.panel.add_pdfs(paths);
    }

    pub fn picked(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if self.tier == Tier::Idle {
            self.idle.collapse(self.now);
        }
        self.submit(paths, SubmitSource::Picker);
    }

    /// Paths given on the command line ("Open with", shell drop onto the executable).
    pub fn open_paths(&mut self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            self.submit(paths, SubmitSource::CommandLine);
        }
    }

    fn submit(&mut self, paths: Vec<PathBuf>, source: SubmitSource) {
        self.dismiss_unsupported();
        let count = paths.len();
        match self.backend.submit(Submission::Paths { paths, source }) {
            Ok(()) => self.awaiting_files = Some(self.now),
            Err(err) => {
                tracing::warn!(%err, count, "submission rejected");
                self.idle.set_visible(true, self.now, self.reduced());
                self.idle.restart(self.now);
                self.report(Err(err));
            }
        }
    }

    /// End of an event batch: submit coalesced drops and (re)start the drag walk.
    pub fn flush_input(&mut self) {
        if !self.pending_drop.is_empty() {
            let paths = std::mem::take(&mut self.pending_drop);
            self.submit(paths, SubmitSource::Drop);
        }
        if self.drag_dirty {
            self.drag_dirty = false;
            self.drag = Some(DragProbe::start(self.drag_paths.clone(), self.waker.clone()));
        }
    }

    // ---------------------------------------------------------------------------------------
    // Time

    /// Advances to `now`: polls the backend and steps every spring.
    pub fn update(&mut self, now: f64) {
        let dt = (now - self.last_step).clamp(0.0, 0.1) as f32;
        self.now = now;
        self.last_step = now;
        let reduced = self.reduced();
        if self.text.poll_system_fonts() {
            self.a11y_dirty = true;
        }
        self.poll_backend();
        self.poll_paste();
        self.poll_export();
        if let Some(probe) = &self.drag {
            let p = probe.progress();
            self.idle.set_drag_summary(&p.count_text(), &p.size_text(), now, reduced);
        }
        self.sync_layout();

        self.chrome.step(dt, reduced);
        self.idle.step(dt, reduced);
        self.mosaic.step(dt, reduced);
        self.mosaic.tick(now, reduced, self.shows_mosaic() && self.mirror.counts().active > 0, dt);
        for t in self.tiles.iter_mut().chain(self.departing.iter_mut()) {
            t.rect.step_with(dt, reduced);
        }
        self.departing.retain(|t| t.alpha.is_animating(now) || t.alpha.target() > 0.0);
        self.sync_panel();
        let pending = self.has_pending_edits();
        self.caption.update(self.totals, &self.mirror, now, self.batch, pending);
        self.step_compartment(dt);
        let mut held = Vec::new();
        self.gestures.tick(now, &mut held);
        self.apply_gestures(held);
        self.step_loupe(dt);
        if self.unsupported.as_ref().and_then(|u| u.until).is_some_and(|end| now >= end) {
            self.dismiss_unsupported();
        }
        if let Some(n) = &mut self.notice {
            if now >= n.until && n.fade.target() > 0.0 {
                n.fade.set(0.0, now, reduced);
            }
            if n.fade.target() == 0.0 && !n.fade.is_animating(now) {
                self.notice = None;
                self.a11y_dirty = true;
            }
        }
        if let Some(t) = self.awaiting_files
            && now - t > DROP_TIMEOUT
            && self.file_count() == 0
        {
            self.awaiting_files = None;
            self.idle.set_visible(true, now, reduced);
            self.idle.restart(now);
        }
        if self.options.os_border {
            // Maximized and full screen have no border; the shader draws their rim.
            let border = (!self.square_corners()).then(|| self.chrome.rim_color(now));
            if self.last_border != Some(border) {
                self.last_border = Some(border);
                self.actions.push(UiAction::SetBorderColor(border));
            }
        }
        if self.mosaic.needs_hover_text()
            && let Some(h) = self.mosaic.hovered()
        {
            let infos: Vec<_> = h
                .files
                .iter()
                .filter_map(|&f| {
                    if h.files.len() == 1 { results::display_file(&*self.backend, f) } else { self.backend.file(f) }
                })
                .collect();
            self.mosaic.set_hover_text(&infos);
        }
        self.sync_file_tip();
    }

    /// The compartment's content: settings read when they moved, filter scanning, the height
    /// it asks for, its events, the text field, the selection highlight and band pips.
    fn sync_panel(&mut self) {
        let (now, reduced) = (self.now, self.reduced());
        self.panel.sync_trim(&*self.backend, &self.waker, now);
        self.panel.sync_documents(&mut *self.backend, &self.waker, &mut self.previews);
        let visible_h = self.compartment_plan().filter(|p| p.paging).map(|p| p.shown_h);
        let files = self.file_count() as u64;
        let wanted = self.panel.sync(panel::Sync {
            backend: &*self.backend,
            text: &mut self.text,
            width: self.size.0,
            t: self.text_scale,
            touch: self.touch,
            now,
            files,
            groups: &self.groups,
            visible_h,
        });
        self.panel.sync_preview(&*self.backend, &self.waker, now, reduced);
        if wanted != self.panel_reported {
            match wanted {
                Some((h, h_min)) => {
                    self.set_compartment(true, h);
                    self.set_compartment_min_height(h_min);
                }
                None => self.set_compartment(false, self.compartment.h_c),
            }
            self.panel_reported = wanted;
        }
        for event in self.panel.take_events() {
            match event {
                panel::PanelEvent::Action(a) => self.actions.push(a),
                panel::PanelEvent::Result(i, action) => self.result_action(i, action),
                panel::PanelEvent::CopyError(message) => {
                    self.copy_feedback = Some("Error copied");
                    self.actions.push(UiAction::CopyText(message));
                }
                panel::PanelEvent::Error(e) => self.report(Err(e)),
                panel::PanelEvent::Closed => {
                    if matches!(self.focus, Some(Focus::Panel(_))) {
                        self.focus = None;
                    }
                }
            }
        }
        self.redraw |= self.panel.take_redraw();
        if let Some(Focus::Panel(stop)) = self.focus
            && !self.panel.stops().contains(&stop)
        {
            self.focus = self.panel.is_open().then(|| self.panel.stops().first().copied().map(Focus::Panel)).flatten();
            self.a11y_dirty = true;
        }
        let top = self.compartment_rect().map_or(self.size.1, |c| c.y);
        let field = self.panel.text_field(self.panel_focus(), top);
        if field != self.text_field {
            self.set_text_field(field);
        }
        // The highlight fades in and out over 180 ms; the last one is kept while it fades.
        let selection = self.panel.selection();
        let lit = selection.group.is_some()
            || selection.file.is_some()
            || !selection.files.is_empty()
            || selection.codec.is_some();
        if lit {
            if selection != self.selection {
                self.a11y_dirty = true;
            }
            self.selection.clone_from(&selection);
        }
        self.selection_fade.set(if lit { 1.0 } else { 0.0 }, now, reduced);
        self.dim_fade.set(if lit && selection.dims { 1.0 } else { 0.0 }, now, reduced);
        // Override pips on bands whose session scope sets values (re-read when settings move).
        let key = (self.backend.settings_generation(), self.mosaic.groups_hash());
        if self.shows_mosaic() && self.pips_read != Some(key) {
            self.pips_read = Some(key);
            let groups: Vec<u8> = self.mosaic.group_counts().map(|(g, _)| g).collect();
            self.band_pips =
                groups.into_iter().filter(|&g| self.backend.has_overrides(&Scope::SessionGroup(g))).collect();
        }
    }

    fn poll_backend(&mut self) {
        let before = self.mirror.len();
        let generation = self.mirror.generation();
        self.backend.drain_cells(&mut self.mirror);
        let cells_changed = self.mirror.generation() != generation;
        self.events.clear();
        let mut events = std::mem::take(&mut self.events);
        self.backend.poll(&mut events);
        let has_events = !events.is_empty();
        let now = self.now;
        let reduced = self.reduced();
        for ev in events.drain(..) {
            match ev {
                BackendEvent::FilesAdded { first, count } => {
                    if self.unsupported.as_ref().is_some_and(|u| u.until.is_none()) {
                        self.dismiss_unsupported();
                    }
                    self.awaiting_files = None;
                    let n = (first + count) as usize;
                    // The session's preview edge follows N and the monitor, never the window.
                    if let Some(e) = preview::preview_edge(n as u64, self.work_px()) {
                        self.previews.shrink_long_edge(e);
                    }
                    if n <= PER_FILE_MAX as usize {
                        let new_indices: Vec<FileIndex> =
                            (first..first + count).filter(|idx| !self.tiles.iter().any(|t| t.index == *idx)).collect();
                        let starts: Vec<f64> = tiles::entrance_times(new_indices.len(), now, reduced).collect();
                        for (k, i) in new_indices.into_iter().enumerate() {
                            let mut t = tiles::Tile::new(i, Rect::default(), starts[k]);
                            t.info = self.backend.file(t.index);
                            self.tiles.push(t);
                        }
                        if self.grouped_tiles && self.can_group_tiles() {
                            self.reorder_tiles();
                            self.laid_out_for = None;
                        }
                    }
                    self.a11y_dirty = true;
                }
                BackendEvent::ResultsImported(files) => {
                    if !files.is_empty() {
                        if let Some(edge) = preview::preview_edge(self.file_count() as u64, self.work_px())
                            && let Some(job) = compare::thumbnails(&*self.backend, &files, edge, self.waker.clone())
                        {
                            self.import_previews.push(job);
                        }
                        self.selected = files.into_iter().collect();
                        self.selection_anchor = self.selected.iter().next().copied();
                        self.focus = None;
                        self.sync_selection_panel();
                        self.redraw = true;
                    }
                }
                BackendEvent::FileUpdated(i) => {
                    if self.file_tip.as_ref().is_some_and(|tip| tip.refers_to(i)) {
                        self.file_tip = None;
                    }
                    self.panel.file_updated(i);
                    if let Some(t) = self.tiles.iter_mut().find(|t| t.index == i) {
                        t.info = self.backend.file(i);
                        self.a11y_dirty = true;
                    }
                }
                BackendEvent::SurfaceReady(i) => {
                    if self.tiles.iter().any(|t| t.index == i) {
                        match self.backend.surface(i) {
                            Some(SurfaceData::Image(p)) => {
                                self.previews.insert(i, &p);
                                if let Some(t) = self.tiles.iter_mut().find(|t| t.index == i) {
                                    t.preview_at = Some(now);
                                }
                            }
                            Some(SurfaceData::Waveform(w)) => {
                                if let Some(t) = self.tiles.iter_mut().find(|t| t.index == i) {
                                    t.waveform = Some(w);
                                }
                            }
                            None => {}
                        }
                    }
                }
                BackendEvent::GroupsChanged => {
                    self.groups = self.backend.groups();
                    self.panel.groups_changed(&*self.backend);
                    if self.grouped_tiles {
                        self.reorder_tiles();
                        self.laid_out_for = None;
                    }
                    self.a11y_dirty = true;
                }
                BackendEvent::SessionCleared => self.clear_session(),
                BackendEvent::Notice(text) => self.show_notice(text),
                BackendEvent::Unsupported(count) => self.show_unsupported(count),
            }
        }
        self.events = events;
        self.import_previews.retain(|job| {
            loop {
                match job.receiver.try_recv() {
                    Ok((index, image)) => {
                        if let Some(tile) = self.tiles.iter_mut().find(|t| t.index == index && t.preview_at.is_none()) {
                            self.previews.insert(index, &image);
                            tile.preview_at = Some(now);
                            self.redraw = true;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break true,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break false,
                }
            }
        });
        let batch = self.backend.run_state(None);
        if batch != self.batch || cells_changed || self.mirror.len() != before || self.totals.discovering || has_events
        {
            self.totals = self.backend.totals();
            let progress = (self.totals.files, self.progress_percent());
            if progress != self.a11y_progress {
                self.a11y_progress = progress;
                self.a11y_dirty = true;
            }
            // Tile labels carry state and progress ("…, compressing 42%").
            if self.tier.is_per_file() {
                self.a11y_dirty = true;
            }
        }
        if batch != self.batch {
            self.batch = batch;
            self.redraw = true;
            self.a11y_dirty = true;
            if let Some(Focus::Batch(action)) = self.focus
                && !run::actions(batch).contains(&action)
            {
                self.focus = run::actions(batch).first().copied().map(Focus::Batch);
            }
            if let Some(p) = self.pointer {
                self.hit = self.hit_test_at(p);
            }
        }
        for t in &mut self.tiles {
            if let Some(c) = self.mirror.get(t.index) {
                t.observe(c, now, reduced);
            }
        }
    }

    fn clear_session(&mut self) {
        self.loupe = None;
        self.export_job = None;
        let (now, reduced) = (self.now, self.reduced());
        for mut t in self.tiles.drain(..) {
            t.alpha.set(0.0, now, reduced);
            self.departing.push(t);
        }
        self.mosaic.clear();
        self.previews.clear();
        self.import_previews.clear();
        self.mirror = CellMirror::new();
        self.totals = Totals::default();
        self.caption = caption::Caption::default();
        self.file_tip = None;
        self.groups.clear();
        self.panel.session_cleared();
        self.selection = panel::Selection::default();
        self.selection_fade.snap(0.0);
        self.dim_fade.snap(0.0);
        self.band_pips.clear();
        self.selected.clear();
        self.selection_anchor = None;
        self.group_bar.clear();
        self.hovered_group_chip = None;
        self.focus = None;
        self.tier = Tier::Idle;
        self.arrangement = Arrangement::Idle;
        self.memory = LayoutMemory { orientation: self.memory.orientation, ..LayoutMemory::default() };
        self.laid_out_for = None;
        self.hovered_tile = None;
        self.hover_left = None;
        self.drag_dim.snap(1.0);
        self.idle.set_visible(true, now, reduced);
        self.idle.restart(now);
        self.a11y_dirty = true;
    }

    /// Work area of the window's monitor in px (preview sizing), or a full-HD default.
    fn work_px(&self) -> (u32, u32) {
        self.work_area.map_or(FALLBACK_WORK_PX, |w| {
            ((w.w * self.scale).round().max(1.0) as u32, (w.h * self.scale).round().max(1.0) as u32)
        })
    }

    /// Recomputes orientation, arrangement, rectangles and label decisions when an input of
    /// the layout key changes: O(N ≤ 100) + O(G) per resize frame.
    fn sync_layout(&mut self) {
        let (now, reduced) = (self.now, self.reduced());
        let n = self.file_count();
        let mosaic_regime = n as u64 > PER_FILE_MAX;
        if mosaic_regime {
            let first = self.mosaic.permutation().0 == 0 || self.tier.is_per_file() || self.tier == Tier::Idle;
            self.mosaic.sync(&self.mirror, now, first);
        }
        let groups = if mosaic_regime { self.mosaic.group_counts().count() } else { 1 };
        let next = tier(n as u64, groups);
        let slab = self.content_rect();
        let slab_px = slab.to_px(self.scale);
        let grouped =
            self.grouped_tiles && self.groups.len() >= 2 && !mosaic_regime && next.is_per_file() && slab.h > 70.0;
        let group_chip_key = if grouped {
            self.groups.iter().fold(0u64, |acc, g| acc.wrapping_mul(31).wrapping_add(u64::from(g.group) ^ g.files))
        } else {
            0
        };
        let key = LayoutKey {
            slab_px,
            scale_bits: self.scale.to_bits(),
            text_scale_bits: self.text_scale.to_bits(),
            tier: next,
            n,
            groups: if mosaic_regime { self.mosaic.groups_hash() } else { 0 },
            generation: self.mosaic.permutation().0,
            grouped_tiles: grouped,
            group_chip_key,
        };
        if self.laid_out_for == Some(key) {
            return;
        }
        let prev = self.laid_out_for;
        let resized = prev.is_some_and(|p| {
            (p.slab_px.w, p.slab_px.h, p.scale_bits, p.text_scale_bits, p.grouped_tiles)
                != (key.slab_px.w, key.slab_px.h, key.scale_bits, key.text_scale_bits, key.grouped_tiles)
        });
        self.laid_out_for = Some(key);
        self.group_bar.clear();
        let mut tile_slab = slab;
        if grouped {
            self.reorder_tiles();
            tile_slab.y += GROUP_BAR_H;
            tile_slab.h = (tile_slab.h - GROUP_BAR_H).max(0.0);
            let style = typo::LABEL.scaled(self.text_scale);
            let mut x = slab.x + 12.0;
            for g in &self.groups {
                let count = self.group_tile_count(g.group);
                if count == 0 {
                    continue;
                }
                let text = format!("{} \u{b7} {count}", self.group_label(g.group));
                let w = (self.text.measure(&text, &style) + 18.0).round();
                if x + w > slab.right() - 12.0 && !self.group_bar.is_empty() {
                    break;
                }
                self.group_bar.push((g.group, Rect::new(x, slab.y + 4.0, w, 22.0)));
                x += w + 6.0;
            }
        }
        let tile_slab_px = tile_slab.to_px(self.scale);
        let from = self.tier;
        let from_arrangement = self.arrangement;
        let from_orientation = self.orientation;
        self.tier = next;
        if from != next {
            self.a11y_dirty = true;
        }
        if next != Tier::Idle && from == Tier::Idle {
            self.idle.set_visible(false, now, reduced);
        }
        // The solver works in logical px of the snapped slab, exactly as `js/layout.js`.
        let (w, h) =
            (f64::from(tile_slab_px.w) / f64::from(self.scale), f64::from(tile_slab_px.h) / f64::from(self.scale));
        let (orientation, arrangement) = resolve(n as u64, w, h, &mut self.memory);
        self.orientation = orientation;
        self.arrangement = arrangement;
        self.grid_area = tile_slab_px;
        if arrangement != from_arrangement || orientation != from_orientation {
            self.a11y_dirty = true;
        }
        match arrangement {
            Arrangement::Idle => {}
            Arrangement::Tiles(spec) => {
                self.mosaic.alpha.set(0.0, now, reduced);
                let targets = tile_rects_px(&spec, tile_slab_px);
                // Same rows and axis: tiles follow the window, snapped; otherwise they spring.
                let same_shape = matches!(from_arrangement, Arrangement::Tiles(p) if p.rows == spec.rows && p.n == spec.n)
                    && orientation == from_orientation;
                let returning = from_arrangement == Arrangement::Compact;
                for (t, r) in self.tiles.iter_mut().zip(&targets) {
                    let r = r.to_logical(self.scale);
                    let fresh = t.rect.value()[2] <= 0.0;
                    if fresh || reduced || returning || (resized && same_shape) {
                        t.rect.snap(r.to_array());
                    } else {
                        t.rect.set_target(r.to_array());
                    }
                    if returning {
                        t.alpha.set(1.0, now, reduced);
                    }
                }
                self.decide_percent_labels(&targets);
            }
            Arrangement::Compact => {
                // Previews stay resident; the tiles return when the slab grows again.
                self.mosaic.set_compact(&self.mirror, n);
                for t in &mut self.tiles {
                    t.alpha.set(0.0, now, reduced);
                }
                if from_arrangement != Arrangement::Compact {
                    if matches!(self.focus, Some(Focus::Tile(_))) {
                        self.focus = None;
                    }
                    self.set_hovered_tile(None);
                    self.hover_left = None;
                }
                self.mosaic.layout(slab, self.scale, orientation, Tier::MicroMosaic, true);
                self.mosaic.alpha.set(1.0, now, reduced);
            }
            Arrangement::Mosaic => {
                let snap = resized || (from.is_mosaic() && reduced) || orientation != from_orientation;
                self.mosaic.layout(slab, self.scale, orientation, next, snap);
                self.mosaic.alpha.set(1.0, now, reduced);
                if from.is_per_file() || from == Tier::Idle {
                    // Morph: each tile flies into its square while fading; the mosaic fades in.
                    let order = FillOrder::for_orientation(orientation);
                    let g = mosaic_geometry(slab_px, n as u64, f64::from(self.scale), order);
                    for (rank, mut t) in self.tiles.drain(..).enumerate() {
                        let r = g.square_rect(rank as u32 / g.k.max(1), self.scale);
                        t.rect.set_target(r.to_array());
                        t.alpha.set(0.0, now, reduced);
                        self.departing.push(t);
                    }
                    self.previews.clear();
                    self.hovered_tile = None;
                    self.hover_left = None;
                    if matches!(self.focus, Some(Focus::Tile(_))) {
                        self.focus = None;
                    }
                }
            }
        }
    }

    /// Percent labels (tiers 3-100): one decision per layout from the smallest tile.
    fn decide_percent_labels(&mut self, targets: &[PxRect]) {
        if !matches!(self.tier, Tier::SingleRow | Tier::GridWrap) {
            self.memory.percent_labels = None;
            return;
        }
        let (min_w, min_h) = crate::layout::smallest_tile(targets, f64::from(self.scale));
        let m = self.labels;
        let error_w = self.text.measure("Error", &m.meta);
        let fit = label_rules::percent_labels_fit(
            min_w,
            min_h,
            f64::from(error_w),
            f64::from(m.baseline),
            f64::from(m.meta_cap),
            self.memory.percent_labels,
        );
        self.memory.percent_labels = Some(fit);
    }

    // ---------------------------------------------------------------------------------------
    // Frames

    /// True while anything on screen is moving (springs, fades, active jobs, decay pulses).
    pub fn needs_frame(&self) -> bool {
        let now = self.now;
        let active_jobs = self.mirror.counts().active > 0 && self.tier != Tier::Idle;
        self.file_tip.as_ref().is_some_and(|tip| tip.show_at <= now && tip.needs_paint())
            || self.chrome.is_animating(now)
            || (self.idle.is_visible(now) && self.idle.is_animating(now))
            || self.tiles.iter().any(|t| t.is_animating(now))
            || !self.departing.is_empty()
            || self.mosaic.is_animating(now)
            || active_jobs
            || self.mirror.is_pulsing()
            || self.notice.as_ref().is_some_and(|n| n.fade.is_animating(now))
            || self.compartment_animating()
            || self.slot.is_animating(now)
            || self.drag_dim.is_animating(now)
            || (self.tier != Tier::Idle && self.idle.release_animating(now))
            || self.panel.needs_frame(now)
            || self.copied_rim
            || self.loupe.as_ref().is_some_and(|l| l.needs_frame(now))
            || self.selection_fade.is_animating(now)
            || self.dim_fade.is_animating(now)
    }

    /// The next time something changes without input (notice expiry, drop timeout, hover
    /// linger, throttled mosaic rebuild).
    pub fn next_wake(&self) -> Option<f64> {
        let mut t: Option<f64> = None;
        let mut at = |v: f64| t = Some(t.map_or(v, |x: f64| x.min(v)));
        if let Some(tip) = self.file_tip.as_ref().filter(|tip| tip.show_at > self.now) {
            at(tip.show_at);
        }
        if let Some(n) = &self.notice {
            at(n.until);
        }
        if let Some(end) = self.unsupported.as_ref().and_then(|u| u.until) {
            at(end);
        }
        if let Some(a) = self.awaiting_files {
            at(a + DROP_TIMEOUT + 0.01);
        }
        if self.tier.is_mosaic() && self.mirror.len() != self.mosaic_built_len() {
            at(self.now + 0.1);
        }
        if let Some((_, left)) = self.hover_left
            && self.now < left + mosaic::HOVER_LINGER
        {
            at(left + mosaic::HOVER_LINGER);
        }
        // The adaptive veil follows the tile aspect once the resize has settled.
        let settle = self.resized_at + tiles::VEIL_SETTLE;
        if self.now < settle && self.tiles.iter().any(|t| t.veil_pending(t.current_rect())) {
            at(settle);
        }
        let c = &self.compartment;
        if c.reconcile {
            at(c.user_resized_at + RESIZE_SETTLE);
        }
        if let Some(since) = c.unanswered_since {
            at(since + REFUSAL + 0.001);
        }
        if let Some(deadline) = self.gestures.deadline() {
            at(deadline);
        }
        if let Some(deadline) = self.panel.next_wake() {
            at(deadline);
        }
        t
    }

    /// Maximized and full-screen windows have square corners (macOS zoom keeps its radius).
    fn square_corners(&self) -> bool {
        match self.mode {
            WindowMode::FullScreen => true,
            WindowMode::Maximized => !cfg!(target_os = "macos"),
            WindowMode::Normal | WindowMode::Arranged => false,
        }
    }

    fn mosaic_built_len(&self) -> usize {
        self.mosaic.group_counts().map(|(_, c)| c as usize).sum()
    }

    /// The accessibility tree changed since `generation`.
    pub fn a11y_generation(&mut self) -> u64 {
        if self.a11y_dirty {
            self.a11y_dirty = false;
            self.a11y_generation += 1;
        }
        self.a11y_generation
    }

    /// Builds the frame into `scene` (rebuilt once if an atlas overflowed while building).
    pub fn build(&mut self, scene: &mut Scene, size_px: (u32, u32)) {
        // Completion pulses count rendered frames.
        if self.mirror.is_pulsing() {
            self.mirror.tick_decay();
        }
        for _ in 0..2 {
            self.build_once(scene, size_px);
            let glyphs = self.text.take_overflow();
            let previews = self.previews.take_overflow();
            if !glyphs && !previews {
                return;
            }
        }
    }

    /// What the bottom-left slot carries now, by priority: message, hovered file, aggregate.
    fn slot_content(&self, slab: Rect) -> Option<label::SlotContent> {
        let now = self.now;
        if slab.h < label_rules::LABELS_MIN_HEIGHT as f32 {
            return None;
        }
        if self.tier != Tier::Idle
            && let Some(n) = self.notice.as_ref().filter(|n| n.fade.target() > 0.0)
        {
            let lines = label::Lines::new(n.text.clone(), "", "");
            return Some(label::SlotContent { key: label::SlotKey::Message(n.seq), lines, area: slab });
        }
        let per_file_labels = matches!(self.tier, Tier::SingleRow | Tier::GridWrap);
        if per_file_labels && matches!(self.arrangement, Arrangement::Tiles(_)) {
            let lingering = self.hover_left.filter(|(_, t)| now < t + mosaic::HOVER_LINGER).map(|(i, _)| i);
            if let Some(tile) = self.hovered_tile.or(lingering).and_then(|i| self.tiles.get(i))
                && !(self.memory.percent_labels == Some(true) && tile.shows_filename(&self.labels))
            {
                let cell = self.mirror.get(tile.index).unwrap_or_default();
                if let Some(lines) = tile.hover_lines(cell, now) {
                    let key = label::SlotKey::File(u64::from(tile.index));
                    return Some(label::SlotContent { key, lines, area: slab });
                }
            }
        }
        if self.shows_mosaic()
            && let Some((key, lines, area)) = self.mosaic.hover_label(self.tier, slab, &self.mirror)
        {
            return Some(label::SlotContent { key: label::SlotKey::File(key), lines, area });
        }
        let aggregate = match self.arrangement {
            Arrangement::Compact => true,
            Arrangement::Mosaic => self.tier == Tier::MicroMosaic,
            Arrangement::Tiles(_) => per_file_labels && self.memory.percent_labels == Some(false),
            Arrangement::Idle => false,
        };
        aggregate.then(|| label::SlotContent {
            key: label::SlotKey::Aggregate,
            lines: mosaic::MosaicModel::aggregate_lines(&self.totals),
            area: slab,
        })
    }

    fn build_once(&mut self, scene: &mut Scene, size_px: (u32, u32)) {
        let now = self.now;
        let reduced = self.reduced();
        self.text.begin_frame();
        let square = self.square_corners();
        let shape = match self.options.shape {
            WindowShape::Shader { radius } => WindowShape::Shader { radius: if square { 0.0 } else { radius } },
            WindowShape::Os => WindowShape::Os,
        };
        scene.begin(size_px, self.scale, now as f32, shape);
        let full = Rect::new(0.0, 0.0, self.size.0, self.size.1);
        let slab = self.content_rect();
        let radius = match shape {
            WindowShape::Shader { radius } => radius,
            WindowShape::Os => 0.0,
        };
        scene.rect(Layer::Surface, full, color::CANVAS_BASE, radius);

        let notice_alpha = self.notice.as_ref().map_or(0.0, |n| n.fade.value(now));
        let labels_shown = slab.h >= label_rules::LABELS_MIN_HEIGHT as f32;
        let mut focus_rect = None;

        // IDLE / DRAG_OVER: a message replaces the hint line.
        let (hint, hint_color, message) = match (&self.notice, &self.unsupported) {
            _ if self.paste_job.is_some() && self.tier == Tier::Idle => {
                ("Processing clipboard…", color::PRIMARY_INK, true)
            }
            (Some(n), _) if notice_alpha > 0.0 && self.tier == Tier::Idle => {
                (n.text.as_str(), color::MUTED_TEXT.fade(notice_alpha), true)
            }
            (_, Some(u)) if self.tier == Tier::Idle => (u.text.as_str(), label::WARNING, true),
            _ => (idle::HINT, Rgba::hex(0x9E9EA7), false),
        };
        let recede = (self.compartment_shown() / self.compartment.h_c.max(1.0)).clamp(0.0, 1.0);
        let frame = idle::IdleFrame {
            area: slab,
            text_scale: self.text_scale,
            recede,
            hint: if labels_shown { hint } else { "" },
            hint_color,
            message,
            now,
            reduced,
        };
        if let Some(r) = self.idle.build(scene, &mut self.text, frame)
            && self.focus == Some(Focus::Slab)
        {
            focus_rect = Some(r);
        }

        // The bottom-left slot decides first, so the labels it claims can yield.
        let content = self.slot_content(slab);
        self.slot.show(content, now, reduced);
        let labels = self.labels;
        let claim = self.slot.claim_box(&mut self.text, &labels, slab.w, self.touch);
        let snap_labels = reduced;
        let dim = self.drag_dim.value(now);
        // The open scope's highlight: the rest of the session dims to 0.35.
        let amount = self.selection_fade.value(now);
        let rest = 1.0 + (DIMMED_CANVAS_OPACITY - 1.0) * self.dim_fade.value(now);
        let sel = &self.selection;
        let lit_files: &[FileIndex] = if !sel.files.is_empty() {
            sel.files.as_slice()
        } else {
            match (&sel.file, &sel.codec) {
                (Some(f), _) => std::slice::from_ref(f),
                (None, Some(c)) => self.panel.codec_files(c),
                (None, None) => &[],
            }
        };
        let highlight = amount > 0.0 || rest < 1.0;
        let matched = sel.files.is_empty() && sel.file.is_none() && sel.codec.is_some();

        // Session
        scene.push_clip(slab);
        if self.shows_mosaic() || self.mosaic.alpha.value(now) > 0.0 {
            let f = mosaic::MosaicFrame {
                tier: if self.arrangement == Arrangement::Compact { Tier::MicroMosaic } else { self.tier },
                groups: &self.groups,
                labels: &labels,
                slab_w: slab.w,
                touch: self.touch,
                slot_claim: if labels_shown { claim } else { Some(slab) },
                snap_labels,
                dim,
                selection: highlight.then(|| mosaic::MosaicSelection {
                    amount,
                    rest,
                    group: sel.group,
                    files: lit_files,
                    brightness: if matched { mosaic::LIT_BRIGHTNESS } else { 1.0 },
                    lit_group: sel.codec.as_deref().and_then(|c| self.panel.codec_group(c)),
                    cells: &self.mirror,
                }),
                pips: &self.band_pips,
                now,
                reduced,
            };
            self.mosaic.build(scene, &mut self.text, f);
        }
        let focused_tile = match self.focus {
            Some(Focus::Tile(i)) if self.focus_visible => Some(i),
            _ => None,
        };
        let settled = now - self.resized_at >= tiles::VEIL_SETTLE;
        let percent = labels_shown && self.memory.percent_labels == Some(true);
        if !self.departing.is_empty() {
            let mut frame = tiles::TileFrame {
                scene: &mut *scene,
                text: &mut self.text,
                previews: &mut self.previews,
                mirror: &self.mirror,
                now,
                reduced,
                tier: Tier::GridWrap,
                area: slab,
                hovered: None,
                focused: None,
                labels: &labels,
                percent: false,
                slot_claim: None,
                touch: self.touch,
                settled,
                snap_labels: true,
                dim,
                selection: None,
                selected_preview: None,
            };
            tiles::build_tiles(&mut self.departing, &mut frame);
        }
        if !self.tiles.is_empty() {
            let grouped_bar = !self.group_bar.is_empty();
            let tile_slab = if grouped_bar {
                Rect::new(slab.x, slab.y + GROUP_BAR_H, slab.w, (slab.h - GROUP_BAR_H).max(0.0))
            } else {
                slab
            };
            if grouped_bar {
                scene.push_clip(tile_slab);
            }
            let mut frame = tiles::TileFrame {
                scene: &mut *scene,
                text: &mut self.text,
                previews: &mut self.previews,
                mirror: &self.mirror,
                now,
                reduced,
                tier: self.tier,
                area: tile_slab,
                hovered: self.hovered_tile,
                focused: focused_tile,
                labels: &labels,
                percent,
                slot_claim: if labels_shown { claim } else { Some(slab) },
                touch: self.touch,
                settled,
                snap_labels,
                dim,
                selection: highlight.then_some(tiles::TileSelection { amount, rest, files: lit_files, matched }),
                selected_preview: if self.loupe.is_none() { self.panel.selected_preview() } else { None },
            };
            if let Some(r) = tiles::build_tiles(&mut self.tiles, &mut frame) {
                focus_rect = Some(r);
            }
            if grouped_bar {
                let px = scene.hairline_px();
                let sep = color::PRIMARY_INK.fade(0.32 * dim);
                let sep_w = px * 2.0;
                for pair in self.tiles.windows(2) {
                    if self.tile_group(pair[0].index) != self.tile_group(pair[1].index) {
                        let prev = pair[0].current_rect();
                        let next = pair[1].current_rect();
                        if (prev.y - next.y).abs() < 4.0 {
                            let x = (prev.right() + next.x) * 0.5;
                            scene.vline(Layer::Overlay, x, next.y + 4.0, next.bottom() - 4.0, sep, sep_w);
                        } else {
                            let y = (prev.bottom() + next.y) * 0.5;
                            scene.hline(Layer::Overlay, tile_slab.x + 8.0, tile_slab.right() - 8.0, y, sep, sep_w);
                        }
                    }
                }
                scene.pop_clip();
                let bar = Rect::new(slab.x, slab.y, slab.w, GROUP_BAR_H);
                scene.rect(Layer::Content, bar, color::CANVAS_BASE, 0.0);
                scene.hline(Layer::Content, slab.x, slab.right(), bar.bottom(), color::HAIRLINE_3, px);
                let chip_style = typo::LABEL.scaled(self.text_scale);
                for &(g, rect) in &self.group_bar {
                    let count = self.group_tile_count(g);
                    let text = format!("{} \u{b7} {count}", self.group_label(g));
                    let selected = self.is_group_selected(g);
                    let hovered = self.hovered_group_chip == Some(g);
                    let fill = if selected {
                        color::ACTIVE_FRONTIER.fade(0.20)
                    } else if hovered {
                        color::HOVER_FILL
                    } else {
                        color::CONTROL_COMPARTMENT
                    };
                    let stroke = if selected { color::ACTIVE_FRONTIER } else { color::HAIRLINE_3 };
                    let ink = if selected || hovered { color::PRIMARY_INK } else { color::MUTED_TEXT };
                    scene.rect(Layer::Content, rect, fill, 6.0);
                    scene.stroke_rect(Layer::Content, rect, stroke, px, 6.0);
                    let tw = self.text.measure(&text, &chip_style);
                    let tx = rect.x + ((rect.w - tw) * 0.5).max(6.0);
                    let ty = rect.center().y + chip_style.size * 0.36;
                    self.text.draw(scene, Layer::Content, &text, &chip_style, ink, Point::new(tx, ty));
                }
            }
        }
        // The slot crosses many squares or tiles from three files up; over one or two tiles it
        // sits on their veiled previews.
        let halo = if self.shows_mosaic() || matches!(self.tier, Tier::SingleRow | Tier::GridWrap) {
            label::Halo::Mosaic
        } else if scene.has_media(Layer::Surface) {
            label::Halo::Text
        } else {
            label::Halo::None
        };
        self.slot.build(scene, &mut self.text, &labels, slab.w, self.touch, dim, halo, now, reduced);
        if self.tier != Tier::Idle
            && let Some(warning) = &self.unsupported
        {
            label::skipped(scene, &mut self.text, &labels, slab, &warning.text, dim);
        }
        if self.tier != Tier::Idle {
            self.idle.build_release(scene, &mut self.text, frame);
        }
        scene.pop_clip();

        // The compartment: its surface, the divider, then its content.
        if let Some(c) = self.compartment_rect() {
            scene.rect(Layer::Compartment, c, color::CONTROL_COMPARTMENT, 0.0);
            scene.hline(Layer::Compartment, 0.0, self.size.0, c.y, color::HAIRLINE_1, scene.hairline_px());
            let frame = panel::DrawFrame {
                area: c,
                t: self.text_scale,
                now,
                reduced,
                focus: self.panel_focus(),
                focus_visible: self.focus_visible,
            };
            self.panel.build(scene, &mut self.text, frame);
        }
        if let Some(tip) = &mut self.file_tip
            && self.now >= tip.show_at
        {
            let mut available = slab;
            if tip.in_panel()
                && let Some(r) = self.panel.error_rect()
            {
                available.h += (r.y - 2.0).max(0.0);
            }
            tip.draw(scene, &mut self.text, available, self.text_scale);
        }

        if labels_shown && self.options.show_backend_status && self.backend.status() == BackendStatus::NotConnected {
            let label = "ENGINE NOT CONNECTED";
            let style = typo::LABEL.scaled(self.text_scale);
            let w = self.text.measure(label, &style);
            let o = Point::new(slab.right() - geometry::CONTENT_INSET - w, slab.bottom() - labels.baseline);
            self.text.draw(scene, Layer::Chrome, label, &style, color::MUTED_TEXT, o);
        }

        if let Some(loupe) = &mut self.loupe {
            loupe.draw(scene, &mut self.text, slab, self.text_scale, now);
        }
        // Chrome: the OS draws the border of normal windows on Windows 11; the shader draws it
        // elsewhere, and the drag-over rim of borderless (maximized, full-screen) windows.
        let rim = if square {
            Some(chrome::RimStyle { radius: 0.0, rest: color::PRIMARY_INK.fade(0.0) })
        } else {
            (!self.options.os_border).then_some(chrome::RimStyle { radius, rest: color::HAIRLINE_1 })
        };
        let params = self.hit_params();
        if chrome::shows_controls(self.size) {
            let settings = chrome::gear_target(self.size.0, params.touch);
            let buttons = chrome::control_target(Control::Minimize, self.size.0, params)
                .union(chrome::control_target(Control::Zoom, self.size.0, params))
                .union(chrome::control_target(Control::Close, self.size.0, params));
            let start = settings.right().min(buttons.right()) + 8.0;
            let end = settings.x.max(buttons.x) - 8.0;
            let bar = Rect::new(start, 0.0, (end - start).max(0.0), slab.y);
            let bar = self.draw_batch(scene, bar);
            self.caption.draw(scene, &mut self.text, bar, self.size.0, self.text_scale);
        }
        self.chrome.build(scene, self.size, params, now, rim);
        if std::mem::take(&mut self.copied_rim) {
            scene.stroke_rect(
                Layer::Chrome,
                Rect::new(0.0, 0.0, self.size.0, self.size.1),
                color::PRIMARY_INK,
                scene.hairline_px(),
                radius,
            );
            self.redraw = true;
            self.waker.wake();
        }
        if self.focus_visible {
            let r = match self.focus {
                Some(Focus::Control(c)) => {
                    let d = chrome::control_target(c, self.size.0, params).center();
                    let half = geometry::CONTROL_DOT_DIAMETER * 0.5;
                    Some(Rect::new(d.x - half, d.y - half, 2.0 * half, 2.0 * half))
                }
                Some(Focus::Gear) => {
                    let g = chrome::gear_target(self.size.0, self.touch).center();
                    let half = geometry::GEAR_SIZE * 0.5;
                    Some(Rect::new(g.x - half, g.y - half, 2.0 * half, 2.0 * half))
                }
                Some(Focus::AddFiles) => chrome::add_files_target(self.size, params).map(|r| {
                    let c = r.center();
                    Rect::new(c.x - 8.0, c.y - 8.0, 16.0, 16.0)
                }),
                Some(Focus::RemoveSelected) => chrome::remove_selected_target(self.size, params).map(|r| {
                    let c = r.center();
                    Rect::new(c.x - 8.0, c.y - 8.0, 16.0, 16.0)
                }),
                Some(Focus::GroupToggle) => chrome::group_toggle_target(self.size, params).map(|r| {
                    let c = r.center();
                    Rect::new(c.x - 8.0, c.y - 8.0, 16.0, 16.0)
                }),
                Some(Focus::Batch(action)) => {
                    chrome::batch_targets(self.size, params).find(|(a, _)| *a == action).map(|(_, r)| {
                        let c = r.center();
                        Rect::new(c.x - 8.0, c.y - 8.0, 16.0, 16.0)
                    })
                }
                _ => focus_rect,
            };
            if let Some(r) = r {
                let y = r.bottom() + 4.0;
                scene.hline(Layer::Chrome, r.x, r.right(), y, color::PRIMARY_INK, scene.hairline_px());
            }
        }
    }
}

/// The scope a click on a group band opens: its group, or the whole session for the merged
/// Other band (no backend scope covers a set of groups).
pub(crate) fn band_scope(group: u8) -> Scope {
    if group == crate::layout::OTHER_GROUP { Scope::SessionAll } else { Scope::SessionGroup(group) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::NoBackend;

    fn ui() -> Ui {
        let mut ui = Ui::new(Box::new(NoBackend), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
        ui.set_size((920.0, 336.0), 1.0);
        ui.update(0.0);
        ui
    }

    #[test]
    fn unsupported_idle_drop_is_durable_until_explicit_dismissal() {
        let mut ui = ui();
        ui.show_unsupported(1);
        ui.update(30.);
        assert_eq!(ui.status_text(), "Unsupported file type");
        assert!(ui.key(Key::Escape, true));
        assert!(ui.unsupported.is_none());
        ui.show_unsupported(2);
        ui.pointer_moved(Point::new(400., 200.));
        ui.primary_button(true);
        ui.primary_button(false);
        assert!(ui.unsupported.is_none());
        assert!(!ui.take_actions().contains(&UiAction::OpenPicker));
    }

    #[test]
    fn clicking_the_inline_error_copies_the_full_diagnostic_without_losing_it() {
        let mut store = panel::tests::Store::new(1, 0);
        let diagnostic = format!("Cannot read frame {}\nDetails: Ω, 日本語.", "9".repeat(650));
        store.error = Some(diagnostic.clone());
        let mut ui = Ui::new(Box::new(store), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.);
        ui.set_size((360., 336.), 1.);
        ui.set_reduced_motion(true);
        ui.update(0.);
        ui.open_scope(Scope::File(0));
        ui.update(0.1);
        ui.update(0.4);
        assert_eq!(ui.panel.error_text(), Some(diagnostic.as_str()));
        assert!(ui.panel.result().is_none());
        let rect = ui.panel.error_rect().unwrap();
        assert!(rect.right() <= 360.);
        let center = rect.center();
        let top = ui.compartment_rect().unwrap().y;
        click(&mut ui, Point::new(center.x, top + center.y));
        ui.update(0.5);
        assert!(ui.take_actions().contains(&UiAction::CopyText(diagnostic.clone())));
        ui.copy_result(Ok(()));
        assert_eq!(ui.status_text(), "Error copied");
        assert_eq!(ui.panel.error_text(), Some(diagnostic.as_str()));
        ui.set_modifiers(command_key());
        assert!(ui.key(Key::Char('c'), true));
        ui.update(0.6);
        assert!(ui.take_actions().contains(&UiAction::CopyText(diagnostic)));
    }

    #[test]
    fn selected_result_uses_the_output_path_and_mixed_batch_notice_expires() {
        for files in [1, 2] {
            let mut store = panel::tests::Store::new(files, 0);
            let output = "images/facade_000 (2).webp";
            store.output = Some(output.into());
            let mut ui = Ui::new(Box::new(store), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.);
            ui.set_size((920., 336.), 1.);
            ui.set_reduced_motion(true);
            ui.update(0.);
            ui.open_scope(Scope::File(0));
            ui.update(0.1);
            assert_eq!(ui.panel.result().unwrap().name, "facade_000 (2).webp");
            for (action, expected) in [
                (ResultAction::Open, UiAction::OpenFile(output.into())),
                (ResultAction::Reveal, UiAction::Reveal(output.into())),
                (ResultAction::CopyPath, UiAction::CopyText(output.into())),
            ] {
                ui.activate(Focus::Panel(panel::Stop::Result(action)));
                ui.update(0.2);
                assert!(ui.take_actions().contains(&expected));
            }
            ui.show_unsupported(1);
            assert_eq!(ui.status_text(), "Skipped 1 unsupported file");
            ui.update(7.);
            assert!(ui.unsupported.is_none());
        }
    }

    #[test]
    fn idle_click_opens_picker_but_drag_moves_window() {
        let mut ui = ui();
        ui.pointer_moved(Point::new(400.0, 200.0));
        ui.primary_button(true);
        ui.primary_button(false);
        assert!(ui.take_actions().contains(&UiAction::OpenPicker));
        ui.primary_button(true);
        ui.pointer_moved(Point::new(410.0, 200.0));
        ui.primary_button(false);
        let actions = ui.take_actions();
        assert!(actions.contains(&UiAction::DragWindow));
        assert!(!actions.contains(&UiAction::OpenPicker));
    }

    #[test]
    fn controls_activate_on_release_over_the_same_dot() {
        let mut ui = ui();
        ui.pointer_moved(chrome::control_target(Control::Close, ui.size().0, ui.hit_params()).center());
        ui.primary_button(true);
        ui.primary_button(false);
        assert!(ui.take_actions().contains(&UiAction::Close));
        ui.pointer_moved(chrome::control_target(Control::Minimize, ui.size().0, ui.hit_params()).center());
        ui.primary_button(true);
        ui.pointer_moved(chrome::control_target(Control::Zoom, ui.size().0, ui.hit_params()).center());
        ui.primary_button(false);
        let a = ui.take_actions();
        assert!(!a.contains(&UiAction::Minimize) && !a.contains(&UiAction::ToggleMaximize));
    }

    #[test]
    fn strip_drags_and_double_click_toggles_maximize() {
        let mut ui = ui();
        ui.pointer_moved(Point::new(400.0, 10.0));
        ui.primary_button(true);
        ui.primary_button(false);
        assert_eq!(ui.take_actions(), vec![UiAction::DragWindow]);
        ui.update(0.2);
        ui.primary_button(true);
        assert!(ui.take_actions().contains(&UiAction::ToggleMaximize));
    }

    #[test]
    fn keyboard_focus_cycles_and_activates() {
        let mut ui = ui();
        assert!(ui.key(Key::Tab, true));
        assert_eq!(ui.focus(), Some(Focus::Control(Control::Close)));
        for _ in 0..4 {
            ui.key(Key::Tab, true);
        }
        assert_eq!(ui.focus(), Some(Focus::Slab));
        ui.key(Key::Enter, true);
        assert!(ui.take_actions().contains(&UiAction::OpenPicker));
        ui.set_modifiers(Modifiers { shift: true, ..Default::default() });
        ui.key(Key::Tab, true);
        assert_eq!(ui.focus(), Some(Focus::Gear));
        assert!(ui.key(Key::Escape, true));
        assert_eq!(ui.focus(), None);
    }

    #[test]
    fn drop_without_engine_returns_to_idle_with_a_notice() {
        let mut ui = ui();
        ui.drag_hovered(PathBuf::from("does-not-exist.png"));
        ui.flush_input();
        ui.file_dropped(PathBuf::from("does-not-exist.png"));
        ui.flush_input();
        ui.update(0.1);
        assert_eq!(ui.tier(), Tier::Idle);
        assert!(ui.notice.as_ref().is_some_and(|n| n.text == "Engine not connected"));
        assert!(ui.idle.is_visible(0.5));
    }

    #[test]
    fn idle_settles_to_zero_frames() {
        let mut ui = ui();
        ui.update(5.0);
        assert!(!ui.needs_frame(), "a static slab renders no frames");
        ui.pointer_moved(Point::new(300.0, 200.0));
        ui.update(5.01);
        assert!(ui.needs_frame(), "the lens follows the pointer");
        let mut t = 5.01;
        while t < 7.0 {
            t += 1.0 / 120.0;
            ui.update(t);
        }
        assert!(!ui.needs_frame(), "pointer at rest: lens settled");
    }

    /// The window layer's side of a frame: apply the requested frame (it is honoured exactly,
    /// as `SetWindowPos` is) and report the new size and origin back.
    fn frame(ui: &mut Ui, t: f64) -> Option<Rect> {
        ui.update(t);
        let r = ui.take_frame_request()?;
        ui.set_placement(Some(Point::new(r.x, r.y)), ui.work_area);
        ui.set_size((r.w, r.h), 1.0);
        Some(r)
    }

    fn run_frames(ui: &mut Ui, from: f64, to: f64) -> Vec<Rect> {
        let mut t = from;
        let mut out = Vec::new();
        while t < to {
            t += 1.0 / 120.0;
            out.extend(frame(ui, t));
        }
        out
    }

    const WORK: Rect = Rect::new(0.0, 0.0, 1707.0, 960.0);

    fn placed(top: f32) -> Ui {
        let mut ui = ui();
        ui.set_placement(Some(Point::new(100.0, top)), Some(WORK));
        ui
    }

    #[test]
    fn compartment_grows_the_window_down_and_back() {
        let mut ui = placed(200.0);
        ui.set_compartment(true, 145.0);
        let mut t = 0.0;
        let mut slabs = Vec::new();
        while t < 1.0 {
            t += 1.0 / 120.0;
            frame(&mut ui, t);
            slabs.push(ui.slab_rect().h);
        }
        assert_eq!(ui.size(), (920.0, 481.0), "slab 336 + H_c 145");
        assert!(slabs.iter().all(|&h| (h - 336.0).abs() < 0.5), "the slab never moves while the window grows");
        assert_eq!(ui.compartment_rect(), Some(Rect::new(0.0, 336.0, 920.0, 145.0)));
        assert!(!ui.compartment_animating(), "settled after a second");
        assert!(ui.take_actions().contains(&UiAction::SetMinInnerSize((360.0, 265.0))), "floor 120 + H_c");
        assert_eq!(ui.rest_frame(), Some(Rect::new(100.0, 200.0, 920.0, 336.0)));

        ui.set_compartment(false, 145.0);
        let frames = run_frames(&mut ui, t, t + 1.0);
        assert!(!frames.is_empty());
        assert_eq!(ui.size(), (920.0, 336.0));
        assert_eq!(ui.origin, Some(Point::new(100.0, 200.0)));
        assert_eq!(ui.compartment_rect(), None);
        assert!(ui.take_actions().contains(&UiAction::SetMinInnerSize(geometry::WINDOW_MIN)));
        assert!(!ui.compartment_animating());
    }

    #[test]
    fn compartment_moves_up_near_the_work_area_bottom_and_returns() {
        // o = 700 + 336 + 145 − 960 = 221: grow and move up to 479, back to 700 on close.
        let mut ui = placed(700.0);
        ui.set_compartment(true, 145.0);
        run_frames(&mut ui, 0.0, 1.0);
        assert_eq!(ui.origin, Some(Point::new(100.0, 479.0)));
        assert_eq!(ui.size().1, 481.0);
        ui.set_compartment(false, 145.0);
        run_frames(&mut ui, 1.0, 2.0);
        assert_eq!(ui.origin, Some(Point::new(100.0, 700.0)));
        assert_eq!(ui.size().1, 336.0);
    }

    #[test]
    fn frame_requests_sample_ahead_and_end_exactly() {
        let mut ui = placed(200.0);
        ui.set_present_lead(1.0 / 120.0);
        ui.set_compartment(true, 145.0);
        let frames = run_frames(&mut ui, 0.0, 1.0);
        let last = *frames.last().unwrap();
        assert_eq!(last, Rect::new(100.0, 200.0, 920.0, 481.0), "one exact request at rest");
        for pair in frames.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            assert!((a.h - b.h).abs() >= 1.0 || a == last || b == last, "steps under 1 px are skipped");
        }
        assert!(frames.iter().all(|r| r.h <= 481.0 + 1.0));
    }

    #[test]
    fn maximize_during_panel_animation_drops_the_unapplied_normal_frame() {
        for mode in [WindowMode::Maximized, WindowMode::Arranged, WindowMode::FullScreen] {
            let mut ui = placed(100.);
            ui.set_compartment(true, 287.);
            ui.update(0.03);
            assert!(ui.frame_request.is_some());
            ui.set_window_mode(mode);
            ui.set_size((1920., 1032.), 1.);
            assert!(ui.take_frame_request().is_none(), "{mode:?} must keep the OS frame");
            assert!(run_frames(&mut ui, 0.03, 1.).is_empty());
            assert_eq!(ui.compartment_rect(), Some(Rect::new(0., 745., 1920., 287.)));
        }
    }

    #[test]
    fn resize_while_a_panel_frame_is_pending_keeps_the_chosen_width() {
        let mut ui = placed(100.);
        ui.set_compartment(true, 287.);
        ui.update(0.03);
        assert!(ui.frame_request.is_some());
        ui.set_size((1056., 608.), 1.);
        assert!(ui.take_frame_request().is_none());
        assert!(run_frames(&mut ui, 0.03, 1.).iter().all(|frame| frame.w == 1056.));
    }

    #[test]
    fn maximized_panel_does_not_ask_the_os_to_reset_the_minimum() {
        let mut ui = placed(100.);
        ui.set_compartment(true, 287.);
        run_frames(&mut ui, 0., 1.);
        assert!(ui.take_actions().iter().any(|a| matches!(a, UiAction::SetMinInnerSize(_))));
        ui.set_maximized(true);
        ui.set_size((1920., 1032.), 1.);
        run_frames(&mut ui, 1., 1.5);
        assert!(!ui.take_actions().iter().any(|a| matches!(a, UiAction::SetMinInnerSize(_))));
        ui.set_compartment(false, 287.);
        ui.set_maximized(false);
        ui.set_size((920., 623.), 1.);
        run_frames(&mut ui, 1.5, 2.);
        assert!(ui.take_actions().contains(&UiAction::SetMinInnerSize(geometry::WINDOW_MIN)));
    }

    #[test]
    fn fixed_frames_inset_without_moving_the_window() {
        let mut ui = placed(200.0);
        ui.set_window_mode(WindowMode::Maximized);
        ui.set_size((1707.0, 960.0), 1.0);
        ui.set_compartment(true, 145.0);
        let frames = run_frames(&mut ui, 0.0, 1.0);
        assert!(frames.is_empty(), "maximized: no frame requests");
        assert_eq!(ui.slab_rect().h, 960.0 - 145.0);
        // Restoring to the normal frame grows it instead.
        ui.set_window_mode(WindowMode::Normal);
        ui.set_size((920.0, 336.0), 1.0);
        run_frames(&mut ui, 1.0, 2.0);
        assert_eq!(ui.size().1, 481.0);
        assert_eq!(ui.slab_rect().h, 336.0);
    }

    #[test]
    fn a_user_resize_owns_the_slab_and_is_reconciled_after_it_settles() {
        let mut ui = placed(100.0);
        ui.set_compartment(true, 145.0);
        let t = 1.0;
        run_frames(&mut ui, 0.0, t);
        // The user drags the bottom edge to 600: the slab takes it (600 − 145).
        ui.update(t + 0.01);
        ui.set_size((920.0, 600.0), 1.0);
        assert_eq!(ui.slab_rect().h, 455.0);
        // Narrowing changes the rung (H_c 145 → 174) mid-resize: the slab absorbs it.
        ui.set_compartment(true, 174.0);
        assert!(frame(&mut ui, t + 0.05).is_none(), "the height is not driven during a live resize");
        assert_eq!(ui.slab_rect().h, 600.0 - 174.0);
        assert!(ui.next_wake().is_some_and(|w| w <= t + 0.01 + RESIZE_SETTLE + 1e-6));
        // 150 ms after the last resize the window springs to slab_h + H_c = 455 + 174.
        run_frames(&mut ui, t + 0.2, t + 1.5);
        assert_eq!(ui.size().1, 629.0);
        assert_eq!(ui.slab_rect().h, 455.0, "narrowing cost the files no height");
    }

    #[test]
    fn an_unanswered_request_insets_until_the_compartment_closes() {
        let mut ui = placed(200.0);
        ui.set_compartment(true, 145.0);
        let mut t = 0.0;
        let mut asked = 0;
        while t < 0.5 {
            t += 1.0 / 120.0;
            ui.update(t);
            asked += usize::from(ui.take_frame_request().is_some());
        }
        assert!(asked > 0);
        assert!(ui.compartment.refused, "no size within 150 ms");
        assert!(ui.take_frame_request().is_none());
        while t < 1.5 {
            t += 1.0 / 120.0;
            ui.update(t);
            assert!(ui.take_frame_request().is_none(), "inset: the window is left alone");
        }
        assert_eq!(ui.slab_rect().h, 336.0 - 145.0);
        ui.set_compartment(false, 145.0);
        ui.set_compartment(true, 145.0);
        assert!(!ui.compartment.refused, "a new open tries Grow again");
    }

    #[test]
    fn modes_square_the_corners_and_drop_the_border() {
        let options = UiOptions { os_border: true, ..UiOptions::default() };
        let mut ui = Ui::new(Box::new(NoBackend), TextSystem::new(), options, Waker::new(|| {}), 0.0);
        ui.update(0.0);
        assert!(ui.take_actions().iter().any(|a| matches!(a, UiAction::SetBorderColor(Some(_)))));
        ui.set_window_mode(WindowMode::Maximized);
        ui.update(0.01);
        assert!(ui.take_actions().contains(&UiAction::SetBorderColor(None)));
        assert_eq!(ui.hit_test_at(Point::new(2.0, 100.0)), Hit::Content, "no resize band when maximized");
    }

    #[test]
    fn full_screen_keys_and_the_esc_chain() {
        let mut ui = ui();
        if !cfg!(target_os = "macos") {
            assert!(ui.key(Key::F11, true));
            assert_eq!(ui.take_actions(), vec![UiAction::ToggleFullscreen]);
        }
        ui.set_window_mode(WindowMode::FullScreen);
        ui.command(Command::Settings);
        ui.update(0.1);
        assert!(ui.compartment_plan().is_some(), "the gear's GLOBAL DEFAULTS opens");
        ui.key(Key::Tab, true);
        assert!(ui.key(Key::Escape, true));
        ui.update(0.2);
        assert!(ui.compartment_plan().is_none(), "compartment first");
        assert!(!ui.take_actions().contains(&UiAction::ToggleFullscreen));
        assert!(ui.key(Key::Escape, true));
        assert!(ui.take_actions().is_empty(), "then the selection");
        assert_eq!(ui.focus(), None);
        assert!(ui.key(Key::Escape, true));
        assert_eq!(ui.take_actions(), vec![UiAction::ToggleFullscreen], "full screen last");
        // The zoom dot leaves full screen too.
        ui.pointer_moved(chrome::control_target(Control::Zoom, ui.size().0, ui.hit_params()).center());
        ui.primary_button(true);
        ui.primary_button(false);
        assert_eq!(ui.take_actions(), vec![UiAction::ToggleFullscreen]);
    }

    #[test]
    fn space_enter_and_arrows_ignore_held_modifiers() {
        let mut ui = ui();
        ui.key(Key::Tab, true);
        ui.set_modifiers(Modifiers { alt: true, ..Default::default() });
        assert!(!ui.key(Key::Enter, true));
        assert!(!ui.key(Key::Space, true));
        assert!(!ui.key(Key::Left, true));
        assert!(ui.take_actions().is_empty());
    }

    #[test]
    fn text_zoom_steps_and_says_so() {
        let mut ui = ui();
        ui.set_text_scale(1.25);
        let ctrl = Modifiers { ctrl: true, logo: cfg!(target_os = "macos"), ..Default::default() };
        ui.set_modifiers(ctrl);
        assert!(ui.key(Key::Char('='), true));
        assert_eq!(ui.take_actions(), vec![UiAction::TextZoom(1.15)]);
        assert_eq!(ui.notice.as_ref().map(|n| n.text.as_str()), Some("Text 115%"));
        assert!((ui.text_scale() - 1.25 * 1.15).abs() < 1e-5);
        ui.key(Key::Char('+'), true);
        ui.key(Key::Char('-'), true);
        assert_eq!(ui.text_zoom(), 1.15);
        ui.key(Key::Char('0'), true);
        assert_eq!(ui.text_zoom(), 1.0);
        assert_eq!(ui.text_scale(), 1.25);
        for _ in 0..10 {
            ui.key(Key::Char('='), true);
        }
        assert_eq!(ui.text_zoom(), 2.0, "the last step");
        assert_eq!(ui.text_scale(), 2.5);
    }

    #[test]
    fn strip_double_click_follows_the_os() {
        let mut ui = ui();
        ui.set_double_click(0.3, 4.0);
        ui.set_strip_double_click(StripAction::Minimize);
        ui.pointer_moved(Point::new(400.0, 10.0));
        ui.primary_button(true);
        ui.primary_button(false);
        ui.update(0.35);
        ui.primary_button(true);
        ui.primary_button(false);
        assert_eq!(ui.take_actions(), vec![UiAction::DragWindow, UiAction::DragWindow], "0.35 s > 0.3 s");
        ui.update(0.5);
        ui.primary_button(true);
        assert_eq!(ui.take_actions(), vec![UiAction::Minimize]);
        ui.update(2.0);
        ui.pointer_moved(Point::new(400.0, 10.0));
        ui.secondary_button(true);
        assert_eq!(ui.take_actions(), vec![UiAction::ShowWindowMenu(Point::new(400.0, 10.0))]);
    }

    #[test]
    fn touch_taps_dots_and_slab_and_slides_off_cancel() {
        let mut ui = ui();
        let p = chrome::control_target(Control::Close, ui.size().0, ui.hit_params()).center();
        ui.pointer_down(1, PointerKind::Touch, p);
        ui.pointer_up(1, PointerKind::Touch, p);
        assert_eq!(ui.take_actions(), vec![UiAction::Close]);
        ui.pointer_down(2, PointerKind::Touch, p);
        ui.pointer_move(2, PointerKind::Touch, Point::new(200.0, 30.0));
        ui.pointer_up(2, PointerKind::Touch, Point::new(200.0, 30.0));
        assert!(ui.take_actions().is_empty(), "sliding off the dot cancels it");
        ui.pointer_down(3, PointerKind::Touch, Point::new(400.0, 200.0));
        ui.pointer_up(3, PointerKind::Touch, Point::new(404.0, 203.0));
        assert_eq!(ui.take_actions(), vec![UiAction::OpenPicker], "a tap on IDLE opens the picker");
    }

    #[test]
    fn touch_drag_in_idle_moves_the_lens_not_the_window() {
        let mut ui = ui();
        ui.pointer_down(1, PointerKind::Touch, Point::new(300.0, 200.0));
        ui.pointer_move(1, PointerKind::Touch, Point::new(360.0, 200.0));
        ui.pointer_up(1, PointerKind::Touch, Point::new(360.0, 200.0));
        assert!(ui.take_actions().is_empty());
        // The mouse drags the window from the same place.
        ui.pointer_down(0, PointerKind::Mouse, Point::new(300.0, 200.0));
        ui.pointer_move(0, PointerKind::Mouse, Point::new(310.0, 200.0));
        assert_eq!(ui.take_actions(), vec![UiAction::DragWindow]);
    }

    #[test]
    fn long_press_wakes_once_at_its_deadline() {
        let mut ui = ui();
        ui.update(1.0);
        ui.pointer_down(1, PointerKind::Touch, Point::new(300.0, 200.0));
        assert_eq!(ui.next_wake(), Some(1.0 + gesture::LONG_PRESS));
        ui.update(1.0 + gesture::LONG_PRESS);
        assert_ne!(ui.next_wake(), Some(1.0 + gesture::LONG_PRESS));
        ui.pointer_up(1, PointerKind::Touch, Point::new(300.0, 200.0));
        assert!(ui.take_actions().is_empty(), "a long press is not a tap");
    }

    #[test]
    fn three_touch_presses_switch_the_posture_and_three_clicks_switch_it_back() {
        let mut ui = ui();
        for i in 0..3 {
            assert!(!ui.touch_posture());
            ui.pointer_down(i, PointerKind::Touch, Point::new(400.0, 300.0));
            ui.pointer_cancel(i, PointerKind::Touch);
        }
        assert!(ui.touch_posture());
        assert_eq!(ui.hit_test_at(Point::new(400.0, 40.0)), Hit::DragStrip, "44 px strip");
        for i in 0..3 {
            assert!(ui.touch_posture());
            ui.pointer_down(10 + i, PointerKind::Mouse, Point::new(400.0, 300.0));
            ui.pointer_up(10 + i, PointerKind::Mouse, Point::new(400.0, 300.0));
        }
        assert!(!ui.touch_posture());
        ui.set_tablet_mode(true);
        assert!(ui.touch_posture(), "tablet mode holds touch posture");
    }

    fn session(images: u32, docs: u32) -> Ui {
        let store = panel::tests::Store::new(images, docs);
        let mut ui = Ui::new(Box::new(store), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
        ui.set_size((920.0, 336.0), 1.0);
        for k in 0..60 {
            ui.update(f64::from(k) / 60.0);
        }
        ui
    }

    fn command_key() -> Modifiers {
        Modifiers { ctrl: !cfg!(target_os = "macos"), logo: cfg!(target_os = "macos"), ..Default::default() }
    }

    fn click(ui: &mut Ui, p: Point) {
        ui.pointer_moved(p);
        ui.primary_button(true);
        ui.primary_button(false);
    }

    #[test]
    fn filter_opens_from_the_keyboard_and_takes_the_typing() {
        let mut ui = session(10, 10);
        ui.set_modifiers(command_key());
        assert!(ui.key(Key::Char('k'), true));
        ui.set_modifiers(Modifiers::default());
        ui.update(1.1);
        assert!(ui.panel.filter_open() && ui.compartment_plan().is_some());
        assert_eq!(ui.focus(), Some(Focus::Panel(panel::Stop::Input)));
        assert!(ui.text_field().is_some_and(|f| !f.numeric), "IME and the touch keyboard follow the input");
        assert!(!ui.key(Key::Char('p'), true), "characters are text, not shortcuts");
        ui.text_input("pdf");
        ui.update(1.2);
        assert_eq!(ui.panel.filter().map(|f| f.query()), Some("pdf"));
        assert_eq!(ui.selection.codec.as_deref(), Some("pdf"), "the type match lights its files");
        assert!(ui.key(Key::Backspace, true), "Backspace edits the input");
        assert_eq!(ui.panel.filter().map(|f| f.query()), Some("pd"));
        assert!(ui.key(Key::Escape, true));
        ui.update(1.3);
        assert!(ui.compartment_plan().is_none() && ui.text_field().is_none());
    }

    #[test]
    fn a_tile_opens_its_file_and_a_click_on_the_dimmed_rest_collapses() {
        let mut ui = session(2, 1);
        let rect = |ui: &Ui, i: usize| ui.tiles[i].current_rect();
        let first = rect(&ui, 0).center();
        click(&mut ui, first);
        ui.update(1.1);
        assert_eq!(ui.panel.scope(), Some(&Scope::File(0)));
        assert!(ui.compartment_plan().is_some());
        assert!(ui.panel.header_text().ends_with("facade_000.png"));
        for k in 0..30 {
            ui.update(1.1 + f64::from(k) / 60.0);
        }
        assert!(ui.dim_fade.value(ui.now) > 0.99, "the rest dims");
        let second = rect(&ui, 2).center();
        click(&mut ui, second);
        ui.update(1.7);
        assert!(!ui.panel.is_open(), "a dimmed tile collapses the compartment");
        // The gear: GLOBAL DEFAULTS, and again to close.
        ui.command(Command::Settings);
        ui.update(1.8);
        assert!(ui.panel.is_global());
        click(&mut ui, first);
        ui.update(1.9);
        assert_eq!(ui.panel.scope(), Some(&Scope::File(0)), "a tile switches GLOBAL DEFAULTS to its file");
        ui.command(Command::Settings);
        ui.update(2.0);
        assert!(ui.panel.is_global(), "the gear switches back");
        ui.command(Command::Settings);
        ui.update(2.1);
        assert!(!ui.panel.is_open());
    }

    #[test]
    fn select_all_opens_the_whole_session() {
        let mut ui = session(3, 3);
        ui.set_modifiers(command_key());
        assert!(ui.key(Key::Char('a'), true));
        ui.update(1.1);
        assert_eq!(ui.panel.scope(), Some(&Scope::SessionAll));
        assert!(ui.panel.header_text().starts_with("SESSION \u{b7} ALL (6)"));
    }

    #[test]
    fn text_reaches_only_a_focused_field() {
        let mut ui = Ui::new(
            Box::new(panel::tests::Store::new(0, 0)),
            TextSystem::new(),
            UiOptions::default(),
            Waker::new(|| {}),
            0.0,
        );
        ui.set_size((920.0, 336.0), 1.0);
        ui.update(0.0);
        ui.text_input("12");
        assert!(ui.text_field().is_none());
        ui.set_modifiers(Modifiers {
            ctrl: !cfg!(target_os = "macos"),
            logo: cfg!(target_os = "macos"),
            ..Default::default()
        });
        assert!(!ui.key(Key::Char('k'), true), "no session, no filter");
    }

    #[test]
    fn multi_selection_remove_button_and_grouped_tile_chips() {
        let mut ui = session(2, 2);
        assert!(chrome::remove_selected_target(ui.size(), ui.hit_params()).is_none());
        let first = ui.tiles[0].current_rect().center();
        let second = ui.tiles[1].current_rect().center();

        click(&mut ui, first);
        ui.update(1.1);
        assert!(chrome::remove_selected_target(ui.size(), ui.hit_params()).is_some());

        ui.set_modifiers(Modifiers { shift: true, ..Modifiers::default() });
        click(&mut ui, second);
        ui.set_modifiers(Modifiers::default());
        ui.update(1.2);
        assert_eq!(ui.panel.scope(), Some(&Scope::Selection { files: vec![0, 1], group: None }));
        assert!(ui.panel.stop_rect(panel::Stop::CombinePdf).is_some());

        let toggle = chrome::group_toggle_target(ui.size(), ui.hit_params()).unwrap().center();
        click(&mut ui, toggle);
        ui.update(1.3);
        assert!(ui.grouped_tiles_active());
        assert_eq!(ui.group_chips().len(), 2);
        let docs_chip = ui.group_chips()[1].1.center();
        click(&mut ui, docs_chip);
        ui.update(1.4);
        assert_eq!(ui.selected_files(), vec![2, 3]);
        click(&mut ui, docs_chip);
        ui.update(1.5);
        assert!(ui.selected_files().is_empty());
        assert!(!ui.panel.is_open());
    }

    #[derive(Clone)]
    struct MockSessionBackend(std::rc::Rc<std::cell::RefCell<MockSessionState>>);

    struct MockSessionState {
        store: panel::tests::Store,
        items: Vec<(u8, String)>,
        run: Option<RunState>,
        commands: Vec<(RunAction, Option<FileIndex>)>,
        removed: Vec<Vec<FileIndex>>,
        clear_pending: bool,
        announce_pending: bool,
        touch_after_renumber: bool,
    }

    impl MockSessionState {
        fn new(items: Vec<(u8, String)>, run: Option<RunState>) -> std::rc::Rc<std::cell::RefCell<Self>> {
            let store = panel::tests::Store::new(items.len() as u32, 0);
            std::rc::Rc::new(std::cell::RefCell::new(MockSessionState {
                store,
                items,
                run,
                commands: Vec::new(),
                removed: Vec::new(),
                clear_pending: false,
                announce_pending: true,
                touch_after_renumber: false,
            }))
        }
    }

    impl Backend for MockSessionBackend {
        fn connect(&mut self, _waker: Waker) {}
        fn status(&self) -> BackendStatus {
            BackendStatus::Connected
        }
        fn submit(&mut self, _submission: Submission) -> Result<(), BackendError> {
            Ok(())
        }
        fn poll(&mut self, events: &mut Vec<BackendEvent>) {
            let mut s = self.0.borrow_mut();
            if std::mem::take(&mut s.clear_pending) {
                events.push(BackendEvent::SessionCleared);
                return;
            }
            if std::mem::take(&mut s.announce_pending) && !s.items.is_empty() {
                let count = s.items.len() as u32;
                events.push(BackendEvent::FilesAdded { first: 0, count });
                events.push(BackendEvent::GroupsChanged);
                if std::mem::take(&mut s.touch_after_renumber) {
                    for i in 0..count {
                        events.push(BackendEvent::FileUpdated(i));
                        events.push(BackendEvent::SurfaceReady(i));
                    }
                }
            }
        }
        fn drain_cells(&mut self, mirror: &mut CellMirror) {
            let s = self.0.borrow();
            if s.clear_pending {
                return;
            }
            if mirror.len() != s.items.len() {
                let cells: Vec<u32> = s
                    .items
                    .iter()
                    .enumerate()
                    .map(|(i, (g, _))| {
                        crate::cells::Cell::pack(*g, crate::cells::CellState::Done, false, 50, (i * 19 % 251) as u8, 0)
                            .0
                    })
                    .collect();
                mirror.replace(&cells);
            }
        }
        fn file(&self, index: FileIndex) -> Option<crate::backend::FileInfo> {
            let s = self.0.borrow();
            let (group, name) = s.items.get(index as usize)?;
            Some(crate::backend::FileInfo {
                name: name.clone(),
                path: None,
                group: *group,
                kind: if *group == 0 {
                    crate::backend::SurfaceKind::Image
                } else {
                    crate::backend::SurfaceKind::Document
                },
                bytes_in: 1_000_000,
                bytes_out: Some(450_000),
                page_aspect: None,
                ssim: None,
                error: None,
            })
        }
        fn surface(&self, _index: FileIndex) -> Option<SurfaceData> {
            None
        }
        fn groups(&self) -> Vec<GroupSummary> {
            let s = self.0.borrow();
            let mut counts = std::collections::BTreeMap::<u8, u64>::new();
            for (g, _) in &s.items {
                *counts.entry(*g).or_default() += 1;
            }
            counts
                .into_iter()
                .map(|(group, files)| GroupSummary {
                    group,
                    name: group_display_name(group).to_owned(),
                    files,
                    bytes_in: files * 1_000_000,
                    bytes_out: files * 450_000,
                    finished: files,
                })
                .collect()
        }
        fn totals(&self) -> Totals {
            let files = self.0.borrow().items.len() as u64;
            Totals { files, finished: files, ..Totals::default() }
        }
        fn value(&self, scope: &Scope, key: &str) -> Option<(crate::backend::ParamValue, crate::backend::Origin)> {
            self.0.borrow().store.value(scope, key)
        }
        fn set_override(
            &mut self,
            scope: Scope,
            key: &str,
            value: crate::backend::ParamValue,
        ) -> Result<(), BackendError> {
            self.0.borrow_mut().store.set_override(scope, key, value)
        }
        fn reset(&mut self, scope: Scope) -> Result<(), BackendError> {
            self.0.borrow_mut().store.reset(scope)
        }
        fn apply(&mut self, scope: Scope) -> Result<(), BackendError> {
            self.0.borrow_mut().store.apply(scope)
        }
        fn undo(&mut self) -> Result<(), BackendError> {
            Err(BackendError::NothingToUndo)
        }
        fn redo(&mut self) -> Result<(), BackendError> {
            Err(BackendError::NothingToRedo)
        }
        fn cancel(&mut self, _target: crate::backend::CancelTarget) -> Result<(), BackendError> {
            Ok(())
        }
        fn run_state(&self, _file: Option<FileIndex>) -> Option<RunState> {
            self.0.borrow().run
        }
        fn run_action(&mut self, action: RunAction, file: Option<FileIndex>) -> Result<(), BackendError> {
            let mut s = self.0.borrow_mut();
            s.commands.push((action, file));
            if action == RunAction::Stop && file.is_none() {
                s.run = Some(RunState::Stopped);
            } else if action == RunAction::Clear && file.is_none() {
                s.items.clear();
                s.run = None;
                s.clear_pending = true;
                s.announce_pending = false;
            }
            Ok(())
        }
        fn remove(&mut self, files: &[FileIndex]) -> Result<(), BackendError> {
            let mut s = self.0.borrow_mut();
            s.removed.push(files.to_vec());
            let remove_set: std::collections::BTreeSet<FileIndex> = files.iter().copied().collect();
            let mut idx = 0u32;
            s.items.retain(|_| {
                let keep = !remove_set.contains(&idx);
                idx += 1;
                keep
            });
            s.clear_pending = true;
            s.announce_pending = !s.items.is_empty();
            s.touch_after_renumber = true;
            Ok(())
        }
        fn global_tabs(&self) -> Vec<crate::backend::GlobalTab> {
            self.0.borrow().store.global_tabs()
        }
        fn settings(&self, scope: &Scope) -> Vec<crate::backend::Setting> {
            self.0.borrow().store.settings(scope)
        }
        fn has_overrides(&self, scope: &Scope) -> bool {
            self.0.borrow().store.has_overrides(scope)
        }
        fn pending_apply(&self, scope: &Scope) -> u64 {
            self.0.borrow().store.pending_apply(scope)
        }
        fn codecs(&self) -> Vec<crate::backend::CodecSummary> {
            Vec::new()
        }
        fn file_names(&self, first: FileIndex, count: u32) -> Vec<String> {
            let s = self.0.borrow();
            let end = (first + count).min(s.items.len() as u32);
            (first..end).map(|i| s.items[i as usize].1.clone()).collect()
        }
        fn codec_members(&self, _codec: &str, _first: FileIndex, _count: u32) -> Vec<FileIndex> {
            Vec::new()
        }
        fn about(&self) -> crate::backend::About {
            self.0.borrow().store.about()
        }
    }

    #[test]
    fn running_toolbar_stop_remove_and_grouping_survive_single_file_removal() {
        let items = vec![
            (0, "a.png".into()),
            (1, "b.pdf".into()),
            (0, "c.png".into()),
            (1, "d.pdf".into()),
            (0, "e.png".into()),
        ];
        let state = MockSessionState::new(items, Some(RunState::Running));
        let mut ui = Ui::new(
            Box::new(MockSessionBackend(state.clone())),
            TextSystem::new(),
            UiOptions::default(),
            Waker::new(|| {}),
            0.0,
        );
        ui.set_size((920.0, 336.0), 1.0);
        for k in 0..10 {
            ui.update(f64::from(k) / 60.0);
        }

        let first_tile = ui.tiles[0].current_rect().center();
        click(&mut ui, first_tile);
        ui.update(0.3);
        let targets = chrome::toolbar_targets(ui.size(), ui.hit_params());
        assert!(targets.iter().any(|(item, _)| *item == chrome::ToolbarItem::Batch(RunAction::Stop)));
        assert!(targets.iter().any(|(item, _)| *item == chrome::ToolbarItem::RemoveSelected));

        let toggle = chrome::group_toggle_target(ui.size(), ui.hit_params()).unwrap().center();
        click(&mut ui, toggle);
        ui.update(0.4);
        assert!(ui.grouped_tiles_active());
        assert_eq!(ui.group_chips().len(), 2);
        let tile_groups: Vec<u8> = ui.tiles.iter().map(|t| ui.tile_group(t.index)).collect();
        assert_eq!(tile_groups, vec![0, 0, 0, 1, 1]);

        let remove_btn = chrome::remove_selected_target(ui.size(), ui.hit_params()).unwrap().center();
        click(&mut ui, remove_btn);
        assert!(!ui.take_actions().iter().any(|a| matches!(a, UiAction::ConfirmClearBatch { .. })));
        assert_eq!(state.borrow().removed, vec![vec![0]]);

        ui.update(0.5);
        ui.update(0.6);
        assert!(ui.grouped_tiles_active(), "grouping stays on after removing one file");
        assert_eq!(ui.group_chips().len(), 2);
        let tile_groups_after: Vec<u8> = ui.tiles.iter().map(|t| ui.tile_group(t.index)).collect();
        assert_eq!(tile_groups_after, vec![0, 0, 1, 1]);

        let stop_btn =
            chrome::batch_targets(ui.size(), ui.hit_params()).find(|(a, _)| *a == RunAction::Stop).unwrap().1.center();
        click(&mut ui, stop_btn);
        assert_eq!(state.borrow().commands, vec![(RunAction::Stop, None)]);

        ui.confirm_clear_batch();
        ui.update(0.7);
        assert!(!ui.grouped_tiles_active(), "explicit clear resets grouping");
        assert!(!ui.grouped_tiles);
    }
}
