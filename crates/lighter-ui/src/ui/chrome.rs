//! Window chrome: caption buttons, the gear, the rim, drag
//! and resize regions. Hit-testing is pure geometry so the headless tests, the client-side input
//! path and the Windows non-client hit test (`WM_NCHITTEST`) share it.

use crate::backend::{RunAction, RunState};
use crate::layout::compartment::WindowMode;
use crate::layout::{Point, Rect};
use crate::motion::{Fade, Spring, SpringParams, duration};
use crate::scene::{Layer, Scene};
use crate::theme::{Rgba, color, geometry, opacity};

/// Edge or corner being resized.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResizeDir {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

/// Stable control identities across platform-specific layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Control {
    Close,
    Minimize,
    Zoom,
}

impl Control {
    pub const ALL: [Control; 3] = [Control::Close, Control::Minimize, Control::Zoom];

    pub fn label(self) -> &'static str {
        match self {
            Control::Close => "Close",
            Control::Minimize => "Minimize",
            Control::Zoom if cfg!(windows) => "Maximize",
            Control::Zoom => "Zoom",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Control::Close => 0,
            Control::Minimize => 1,
            Control::Zoom => 2,
        }
    }
}

/// What the pointer is over, in priority order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Hit {
    Resize(ResizeDir),
    Control(Control),
    Gear,
    AddFiles,
    GroupToggle,
    RemoveSelected,
    Batch(RunAction),
    /// The top strip (moves the window).
    DragStrip,
    Content,
    Outside,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ToolbarItem {
    AddFiles,
    Batch(RunAction),
    RemoveSelected,
    GroupToggle,
}

/// What a strip double-click does (the OS setting, read on the settings thread).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StripAction {
    /// Maximize ⇄ restore (macOS: zoom).
    #[default]
    Zoom,
    Minimize,
    /// The window menu (GNOME `menu`).
    Menu,
    None,
}

/// Everything besides the window size that moves a chrome target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitParams {
    pub mode: WindowMode,
    /// Touch posture: 44 px targets, the wider resize band and strip.
    pub touch: bool,
    /// Gap between the dots: 8, springing to 16 in touch posture.
    pub gap: f32,
    pub batch: Option<RunState>,
    pub has_selection: bool,
    pub can_group_tiles: bool,
    pub grouped_tiles: bool,
}

impl HitParams {
    /// Mouse posture in a normal window.
    pub const MOUSE: HitParams = HitParams {
        mode: WindowMode::Normal,
        touch: false,
        gap: geometry::CONTROL_DOT_GAP,
        batch: None,
        has_selection: false,
        can_group_tiles: false,
        grouped_tiles: false,
    };

    pub fn new(mode: WindowMode, touch: bool, gap: f32) -> HitParams {
        HitParams { mode, touch, gap, batch: None, has_selection: false, can_group_tiles: false, grouped_tiles: false }
    }

    fn pitch(self) -> f32 {
        geometry::CONTROL_DOT_DIAMETER + self.gap
    }

    /// Resize band width (none when the frame is fixed by the OS).
    pub fn resize_band(self) -> Option<f32> {
        self.mode.resizable().then_some(if self.touch { geometry::RESIZE_EDGE_TOUCH } else { geometry::RESIZE_EDGE })
    }

    /// Height of the strip that moves the window.
    pub fn strip_height(self) -> f32 {
        geometry::titlebar_height(self.touch)
    }
}

/// Mouse targets: 34 tall, centred on the chrome line (y 9-43); touch: 44 (y 4-48).
fn target_height(touch: bool) -> f32 {
    if touch { geometry::TOUCH_TARGET } else { MOUSE_TARGET_H }
}

const MOUSE_TARGET_H: f32 = 34.0;
/// The outer dot cells reach this much further out than half a pitch.
const OUTER_CELL_EXTRA: f32 = 8.0;
/// The gear's mouse target is 40 × 40 (touch 44 × 44).
const GEAR_TARGET: f32 = 40.0;

/// Centre of control dot `i` at rest in mouse posture: (26, 26), (46, 26), (66, 26).
pub fn dot_center(i: usize) -> Point {
    dot_center_with(i, geometry::CONTROL_DOT_GAP)
}

/// Centre of control dot `i` for a dot gap `gap` (8 → 16 in touch posture, pitch 20 → 28).
pub fn dot_center_with(i: usize, gap: f32) -> Point {
    let (x, _) = geometry::CONTROL_DOT_ORIGIN;
    let r = geometry::CONTROL_DOT_DIAMETER * 0.5;
    let pitch = geometry::CONTROL_DOT_DIAMETER + gap;
    Point::new(x + r + i as f32 * pitch, geometry::CHROME_LINE_Y)
}

/// Dot centre and radius snapped for scale `s`: the diameter is
/// `round(12·s)` px, centred on a pixel edge when even and on a pixel centre when odd.
pub fn dot_snapped(i: usize, s: f32) -> (Point, f32) {
    dot_snapped_with(i, s, geometry::CONTROL_DOT_GAP)
}

pub fn dot_snapped_with(i: usize, s: f32, gap: f32) -> (Point, f32) {
    let c = dot_center_with(i, gap);
    let d = (geometry::CONTROL_DOT_DIAMETER * s).round().max(1.0);
    let snap = |v: f32| if (d as u32).is_multiple_of(2) { (v * s).round() } else { (v * s).floor() + 0.5 };
    (Point::new(snap(c.x) / s, snap(c.y) / s), d * 0.5 / s)
}

/// Target of control dot `i` in mouse posture at rest.
pub fn dot_hit_rect(i: usize) -> Rect {
    dot_target(i, HitParams::MOUSE)
}

/// Target of control dot `i`: a cell as wide as the pitch (the outer cells 8 further out),
/// 34 tall on the chrome line (touch: 44, each dot owning `pitch × 44`).
pub fn dot_target(i: usize, params: HitParams) -> Rect {
    let c = dot_center_with(i, params.gap);
    let half = params.pitch() * 0.5;
    let h = target_height(params.touch);
    let left = if i == 0 { half + OUTER_CELL_EXTRA } else { half };
    let right = if i == 2 { half + OUTER_CELL_EXTRA } else { half };
    Rect::new(c.x - left, c.y - h * 0.5, left + right, h)
}

/// The whole cluster (hovering anywhere over it reveals the glyphs).
pub fn cluster_rect(params: HitParams) -> Rect {
    dot_target(0, params).union(dot_target(2, params))
}

const BUTTON_WIDTH: f32 = 46.0;

/// Shared by caption painting, focus, AccessKit and WM_NCHITTEST.
pub fn control_target(c: Control, width: f32, params: HitParams) -> Rect {
    if cfg!(windows) {
        let from_right = match c {
            Control::Close => 1.0,
            Control::Zoom => 2.0,
            Control::Minimize => 3.0,
        };
        Rect::new(width - BUTTON_WIDTH * from_right, 0.0, BUTTON_WIDTH, params.strip_height())
    } else {
        dot_target(c.index(), params)
    }
}

pub fn gear_center(width: f32) -> Point {
    gear_target(width, false).center()
}

/// The gear's mouse target (40 × 40).
pub fn gear_hit_rect(width: f32) -> Rect {
    gear_target(width, false)
}

/// The gear's target: 40 × 40, touch 44 × 44, centred on the gear.
pub fn gear_target(width: f32, touch: bool) -> Rect {
    if cfg!(windows) {
        let height = HitParams { touch, ..HitParams::MOUSE }.strip_height();
        return Rect::new(0.0, 0.0, BUTTON_WIDTH, height);
    }
    let c = Point::new(width - geometry::GEAR_CENTER_FROM_RIGHT, geometry::CHROME_LINE_Y);
    let s = if touch { geometry::TOUCH_TARGET } else { GEAR_TARGET };
    Rect::new(c.x - s * 0.5, c.y - s * 0.5, s, s)
}

pub(super) fn draw_plus(scene: &mut Scene, layer: Layer, center: Point, size: f32, ink: Rgba) {
    let s = scene.scale;
    let weight = (size * s / 8.).round().max(1.);
    // Snap the centre once so the four arms stay equal at fractional scales.
    let snap = |v: f32| ((v * s - weight * 0.5).round() + weight * 0.5) / s;
    let x = snap(center.x);
    let y = snap(center.y);
    let arm = ((size * s - weight) * 0.5).round().max(1.) / s;
    scene.line(layer, Point::new(x - arm, y), Point::new(x + arm, y), weight, ink);
    scene.line(layer, Point::new(x, y - arm), Point::new(x, y + arm), weight, ink);
}

/// Below 160 × 64 the dots and the gear hide; their actions stay on the keyboard.
pub fn shows_controls(size: (f32, f32)) -> bool {
    let min_w = if cfg!(windows) { BUTTON_WIDTH * 4.0 } else { geometry::CHROME_MIN.0 };
    size.0 >= min_w && size.1 >= geometry::CHROME_MIN.1
}

fn resize_hit(p: Point, size: (f32, f32), band: f32) -> Option<ResizeDir> {
    let (w, h) = size;
    let c = band * 2.0;
    let (l, r, t, b) = (p.x < band, p.x >= w - band, p.y < band, p.y >= h - band);
    let (lc, rc, tc, bc) = (p.x < c, p.x >= w - c, p.y < c, p.y >= h - c);
    match () {
        _ if (t && lc) || (l && tc) => Some(ResizeDir::NorthWest),
        _ if (t && rc) || (r && tc) => Some(ResizeDir::NorthEast),
        _ if (b && lc) || (l && bc) => Some(ResizeDir::SouthWest),
        _ if (b && rc) || (r && bc) => Some(ResizeDir::SouthEast),
        _ if t => Some(ResizeDir::North),
        _ if b => Some(ResizeDir::South),
        _ if l => Some(ResizeDir::West),
        _ if r => Some(ResizeDir::East),
        _ => None,
    }
}

/// Always on the settings side of the title bar, outside the OS controls.
pub(crate) fn toolbar_targets(size: (f32, f32), params: HitParams) -> Vec<(ToolbarItem, Rect)> {
    let gear = gear_target(size.0, params.touch);
    let buttons = control_target(Control::Close, size.0, params)
        .union(control_target(Control::Zoom, size.0, params))
        .union(control_target(Control::Minimize, size.0, params));
    let mut items = Vec::with_capacity(5);
    if params.batch.is_some() || params.has_selection || params.can_group_tiles {
        items.push(ToolbarItem::AddFiles);
    }
    let mut emitted_remove = false;
    for &a in super::run::actions(params.batch) {
        if a == RunAction::Clear && params.has_selection {
            items.push(ToolbarItem::RemoveSelected);
            emitted_remove = true;
        } else {
            items.push(ToolbarItem::Batch(a));
        }
    }
    if params.has_selection && !emitted_remove {
        items.push(ToolbarItem::RemoveSelected);
    }
    if params.can_group_tiles {
        items.push(ToolbarItem::GroupToggle);
    }
    let pitch = if params.touch { geometry::TOUCH_TARGET } else { 31. };
    let space = if cfg!(windows) { buttons.x - gear.right() } else { gear.x - buttons.right() };
    // At the minimum width four touch targets can fit edge to edge.
    if !shows_controls(size) || space < items.len() as f32 * pitch {
        return Vec::new();
    }
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            let dx = i as f32 * pitch;
            let x = if cfg!(windows) { gear.right() + dx } else { gear.x - dx - pitch };
            (item, Rect::new(x, 0., pitch, params.strip_height()))
        })
        .collect()
}

/// Active batch controls (excludes `RemoveSelected` when a selection takes Clear's slot).
pub(crate) fn batch_targets(size: (f32, f32), params: HitParams) -> impl Iterator<Item = (RunAction, Rect)> {
    toolbar_targets(size, params).into_iter().filter_map(|(item, r)| match item {
        ToolbarItem::Batch(a) => Some((a, r)),
        _ => None,
    })
}

pub(crate) fn add_files_target(size: (f32, f32), params: HitParams) -> Option<Rect> {
    toolbar_targets(size, params).into_iter().find_map(|(item, r)| (item == ToolbarItem::AddFiles).then_some(r))
}

pub(crate) fn remove_selected_target(size: (f32, f32), params: HitParams) -> Option<Rect> {
    toolbar_targets(size, params).into_iter().find_map(|(item, r)| (item == ToolbarItem::RemoveSelected).then_some(r))
}

pub(crate) fn group_toggle_target(size: (f32, f32), params: HitParams) -> Option<Rect> {
    toolbar_targets(size, params).into_iter().find_map(|(item, r)| (item == ToolbarItem::GroupToggle).then_some(r))
}

fn control_hit(p: Point, size: (f32, f32), params: HitParams) -> Option<Hit> {
    if !shows_controls(size) {
        return None;
    }
    if let Some(c) = Control::ALL.into_iter().find(|&c| control_target(c, size.0, params).contains(p)) {
        return Some(Hit::Control(c));
    }
    if gear_target(size.0, params.touch).contains(p) {
        return Some(Hit::Gear);
    }
    if p.y < params.strip_height() {
        return toolbar_targets(size, params).into_iter().find(|(_, r)| r.contains(p)).map(|(item, _)| match item {
            ToolbarItem::Batch(a) => Hit::Batch(a),
            ToolbarItem::RemoveSelected => Hit::RemoveSelected,
            ToolbarItem::AddFiles => Hit::AddFiles,
            ToolbarItem::GroupToggle => Hit::GroupToggle,
        });
    }
    None
}

/// In touch posture the controls take precedence over the resize band.
pub fn hit_test(p: Point, size: (f32, f32), params: HitParams) -> Hit {
    let (w, h) = size;
    if p.x < 0.0 || p.y < 0.0 || p.x >= w || p.y >= h {
        return Hit::Outside;
    }
    if params.touch
        && let Some(hit) = control_hit(p, size, params)
    {
        return hit;
    }
    if let Some(band) = params.resize_band()
        && let Some(dir) = resize_hit(p, size, band)
    {
        return Hit::Resize(dir);
    }
    if let Some(hit) = control_hit(p, size, params) {
        return hit;
    }
    if p.y < params.strip_height() {
        return Hit::DragStrip;
    }
    Hit::Content
}

/// Windows `WM_NCHITTEST` answers (winuser.h values), so the OS runs Snap Layouts, the system
/// menu, Aero Snap and touch move/resize natively.
pub mod nc {
    pub const HTNOWHERE: u32 = 0;
    pub const HTCLIENT: u32 = 1;
    pub const HTCAPTION: u32 = 2;
    pub const HTMINBUTTON: u32 = 8;
    pub const HTMAXBUTTON: u32 = 9;
    pub const HTLEFT: u32 = 10;
    pub const HTRIGHT: u32 = 11;
    pub const HTTOP: u32 = 12;
    pub const HTTOPLEFT: u32 = 13;
    pub const HTTOPRIGHT: u32 = 14;
    pub const HTBOTTOM: u32 = 15;
    pub const HTBOTTOMLEFT: u32 = 16;
    pub const HTBOTTOMRIGHT: u32 = 17;
    pub const HTCLOSE: u32 = 20;

    /// The three caption-button codes the dots answer with.
    pub fn is_dot(code: u32) -> bool {
        matches!(code, HTCLOSE | HTMINBUTTON | HTMAXBUTTON)
    }
}

/// The `WM_NCHITTEST` code of `hit`: resize edges, dots as caption buttons, the gear and the
/// content as client, the strip as caption. Full screen is all client: nothing to drag or
/// snap, and the zoom dot leaves full screen through the client path.
pub fn nc_code(hit: Hit, mode: WindowMode) -> u32 {
    if mode == WindowMode::FullScreen {
        return if hit == Hit::Outside { nc::HTNOWHERE } else { nc::HTCLIENT };
    }
    match hit {
        Hit::Resize(ResizeDir::North) => nc::HTTOP,
        Hit::Resize(ResizeDir::South) => nc::HTBOTTOM,
        Hit::Resize(ResizeDir::East) => nc::HTRIGHT,
        Hit::Resize(ResizeDir::West) => nc::HTLEFT,
        Hit::Resize(ResizeDir::NorthEast) => nc::HTTOPRIGHT,
        Hit::Resize(ResizeDir::NorthWest) => nc::HTTOPLEFT,
        Hit::Resize(ResizeDir::SouthEast) => nc::HTBOTTOMRIGHT,
        Hit::Resize(ResizeDir::SouthWest) => nc::HTBOTTOMLEFT,
        Hit::Control(Control::Close) => nc::HTCLOSE,
        Hit::Control(Control::Minimize) => nc::HTMINBUTTON,
        Hit::Control(Control::Zoom) => nc::HTMAXBUTTON,
        Hit::DragStrip => nc::HTCAPTION,
        Hit::Gear | Hit::AddFiles | Hit::GroupToggle | Hit::RemoveSelected | Hit::Batch(_) | Hit::Content => {
            nc::HTCLIENT
        }
        Hit::Outside => nc::HTNOWHERE,
    }
}

/// How the window edge is drawn this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RimStyle {
    /// Corner radius of the stroke.
    pub radius: f32,
    /// Colour at rest; the drag-over rim lerps it to `primary_ink`. Transparent when the
    /// window has no border (maximized, full screen): only the rim shows.
    pub rest: Rgba,
}

/// Animated chrome state.
#[derive(Debug)]
pub struct Chrome {
    hovered: Option<Control>,
    cluster_hover: Fade,
    gear_hover: Fade,
    gear_pressed: bool,
    gear_open: Spring,
    rim: Fade,
    /// The dot gap, 8 → 16 in touch posture on the structure spring.
    gap: Spring,
    pressed: Option<Control>,
}

impl Default for Chrome {
    fn default() -> Self {
        Chrome::new()
    }
}

impl Chrome {
    pub fn new() -> Chrome {
        Chrome {
            hovered: None,
            cluster_hover: Fade::with_durations(0.0, duration::HOVER, duration::HOVER),
            gear_hover: Fade::with_durations(0.0, duration::HOVER, duration::HOVER),
            gear_pressed: false,
            gear_open: Spring::new(SpringParams::STRUCTURE, 0.0).with_precision(0.05),
            rim: Fade::with_durations(0.0, duration::HOVER, duration::FADE_IN),
            gap: Spring::new(SpringParams::STRUCTURE, geometry::CONTROL_DOT_GAP).with_precision(0.01),
            pressed: None,
        }
    }

    pub fn set_hover(&mut self, hit: Hit, pointer: Option<Point>, params: HitParams, now: f64, reduced: bool) -> bool {
        let old = self.hovered;
        self.hovered = if let Hit::Control(c) = hit { Some(c) } else { None };
        let over_cluster = !cfg!(windows) && pointer.is_some_and(|p| cluster_rect(params).contains(p));
        self.cluster_hover.set(if over_cluster { 1.0 } else { 0.0 }, now, reduced);
        self.gear_hover.set(if hit == Hit::Gear { 1.0 } else { 0.0 }, now, reduced);
        cfg!(windows) && self.hovered != old
    }

    pub fn set_pressed(&mut self, control: Option<Control>) {
        self.pressed = control;
    }

    pub fn set_gear_pressed(&mut self, pressed: bool) {
        self.gear_pressed = pressed;
    }

    pub fn pressed(&self) -> Option<Control> {
        self.pressed
    }

    /// Touch posture springs the dot gap 8 → 16 (pitch 20 → 28); nothing else changes.
    pub fn set_touch(&mut self, touch: bool) {
        let gap = if touch { geometry::CONTROL_DOT_GAP_TOUCH } else { geometry::CONTROL_DOT_GAP };
        self.gap.set_target(gap);
    }

    /// The dot gap now.
    pub fn gap(&self) -> f32 {
        self.gap.value()
    }

    /// Gear rotation follows the compartment: 0° closed, 60° open (structure spring).
    pub fn set_gear_open(&mut self, open: bool) {
        self.gear_open.set_target(if open { geometry::GEAR_OPEN_ROTATION_DEG } else { 0.0 });
    }

    pub fn gear_rotation(&self) -> f32 {
        self.gear_open.value()
    }

    /// Drag-over rim: `hairline_1 → primary_ink` in 120 ms, back in 180 ms.
    pub fn set_rim(&mut self, active: bool, now: f64, reduced: bool) {
        self.rim.set(if active { 1.0 } else { 0.0 }, now, reduced);
    }

    pub fn rim_color(&self, now: f64) -> Rgba {
        color::HAIRLINE_1.lerp(color::PRIMARY_INK, self.rim.value(now))
    }

    /// The rim's strength (0 at rest, 1 during drag-over).
    pub fn rim_value(&self, now: f64) -> f32 {
        self.rim.value(now)
    }

    pub fn step(&mut self, dt: f32, reduced: bool) {
        self.gear_open.step_with(dt, reduced);
        self.gap.step_with(dt, reduced);
    }

    pub fn is_animating(&self, now: f64) -> bool {
        self.cluster_hover.is_animating(now)
            || self.gear_hover.is_animating(now)
            || self.rim.is_animating(now)
            || !self.gear_open.is_settled()
            || !self.gap.is_settled()
    }

    /// The opaque client surface covers the system frame. Retain native non-client
    /// button roles and paint their glyphs inside the same bounds at each DPI.
    fn caption_buttons(&self, scene: &mut Scene, width: f32, params: HitParams) {
        let weight = scene.hairline_px();
        for c in Control::ALL {
            let r = control_target(c, width, params);
            let hot = self.hovered == Some(c);
            let down = self.pressed == Some(c);
            let bg = if !(hot || down) {
                color::CANVAS_BASE
            } else if c == Control::Close {
                Rgba::hex(if down { 0xB42B35 } else { 0xC42B1C })
            } else if down {
                color::HAIRLINE_3
            } else {
                color::HAIRLINE_2
            };
            if hot || down {
                scene.rect(Layer::Chrome, r, bg, 0.0);
            }
            let ink = color::PRIMARY_INK.fade(if hot { 1.0 } else { 0.88 });
            let center = r.center();
            let snap = |v: f32| (v * scene.scale).round() / scene.scale;
            let x = snap(center.x - 5.0);
            let y = snap(center.y - 5.0);
            let side = snap(10.0);
            match c {
                Control::Minimize => scene.hline(Layer::Chrome, x, x + side, center.y, ink, weight),
                Control::Zoom if !params.mode.resizable() => {
                    let d = snap(2.0);
                    let front = Rect::new(x, y + d, side - d, side - d);
                    scene.stroke_rect(Layer::Chrome, Rect::new(x + d, y, front.w, front.h), ink, weight, 0.0);
                    scene.rect(Layer::Chrome, front, bg, 0.0);
                    scene.stroke_rect(Layer::Chrome, front, ink, weight, 0.0);
                }
                Control::Zoom => scene.stroke_rect(Layer::Chrome, Rect::new(x, y, side, side), ink, weight, 0.0),
                Control::Close => {
                    for (a, b) in [(x, x + side), (x + side, x)] {
                        scene.line(Layer::Chrome, Point::new(a, y), Point::new(b, y + side), weight, ink);
                    }
                }
            }
        }
    }

    pub fn build(&self, scene: &mut Scene, size: (f32, f32), params: HitParams, now: f64, rim: Option<RimStyle>) {
        let hover = self.cluster_hover.value(now);
        let hair = scene.hairline_px();
        let gap = self.gap.value();
        if cfg!(windows) && shows_controls(size) {
            self.caption_buttons(scene, size.0, params);
        }
        let controls = if !cfg!(windows) && shows_controls(size) { &Control::ALL[..] } else { &[] };
        let (rest, hot) = (opacity::CONTROL_REST, opacity::CONTROL_HOVER);
        let dot_alpha = rest + (hot - rest) * hover;
        for &c in controls {
            let (center, r) = dot_snapped_with(c.index(), scene.scale, gap);
            let a = if self.pressed == Some(c) { 1.0 } else { dot_alpha };
            scene.circle(Layer::Chrome, center, r, color::PRIMARY_INK.fade(a));
            if hover > 0.0 {
                let g = color::CANVAS_BASE.fade(hover);
                // Glyph half-extent: 45 % of the dot radius × 2.
                let k = 0.45 * r;
                let line = |scene: &mut Scene, a: (f32, f32), b: (f32, f32)| {
                    scene.line(
                        Layer::Chrome,
                        Point::new(center.x + a.0, center.y + a.1),
                        Point::new(center.x + b.0, center.y + b.1),
                        hair,
                        g,
                    );
                };
                match c {
                    Control::Close => {
                        line(scene, (-k, -k), (k, k));
                        line(scene, (-k, k), (k, -k));
                    }
                    Control::Minimize => line(scene, (-k - 0.4, 0.0), (k + 0.4, 0.0)),
                    Control::Zoom => {
                        let k = k + 0.4;
                        line(scene, (-k, 0.0), (k, 0.0));
                        line(scene, (0.0, -k), (0.0, k));
                    }
                }
            }
        }
        let open = (self.gear_open.value() / geometry::GEAR_OPEN_ROTATION_DEG).clamp(0.0, 1.0);
        let gear_hover = self.gear_hover.value(now);
        let (rest, hot) = (opacity::GEAR_REST, opacity::GEAR_HOVER);
        let base = rest + (hot - rest) * gear_hover;
        let alpha = base + (opacity::GEAR_OPEN - base) * open;
        if shows_controls(size) {
            let center = gear_target(size.0, params.touch).center();
            let bg = Rect::new(center.x - 14.0, center.y - 14.0, 28.0, 28.0);
            if self.gear_pressed {
                scene.rect(Layer::Chrome, bg, color::PRESS_FILL, 6.0);
            } else if gear_hover > 0.0 {
                scene.rect(Layer::Chrome, bg, color::HOVER_FILL.fade(gear_hover), 6.0);
            }
            scene.gear(
                Layer::Chrome,
                center,
                if cfg!(windows) { 16.0 } else { geometry::GEAR_SIZE },
                self.gear_open.value(),
                color::PRIMARY_INK.fade(alpha),
            );
        }
        if let Some(style) = rim {
            let px = scene.hairline_px();
            let c = style.rest.lerp(color::PRIMARY_INK, self.rim.value(now));
            scene.stroke_rect(Layer::Chrome, Rect::new(0.0, 0.0, size.0, size.1), c, px, style.radius);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (f32, f32) = (920.0, 336.0);
    const M: HitParams = HitParams::MOUSE;

    fn touch(gap: f32) -> HitParams {
        HitParams::new(WindowMode::Normal, true, gap)
    }

    #[test]
    fn dots_and_gear_share_the_chrome_line() {
        let centres: Vec<(f32, f32)> = (0..3).map(|i| (dot_center(i).x, dot_center(i).y)).collect();
        assert_eq!(centres, vec![(26.0, 26.0), (46.0, 26.0), (66.0, 26.0)]);
        if cfg!(windows) {
            assert_eq!(gear_center(920.0), Point::new(23.0, 18.0));
        } else {
            assert_eq!(gear_center(920.0), Point::new(893.0, 26.0));
        }
        let wide: Vec<f32> = (0..3).map(|i| dot_center_with(i, 16.0).x).collect();
        assert_eq!(wide, vec![26.0, 54.0, 82.0], "touch pitch 28");
    }

    #[test]
    fn dots_snap_to_the_pixel_grid() {
        for (s, d, c) in
            [(1.0, 12.0, 26.0), (1.25, 15.0, 32.5), (1.5, 18.0, 39.0), (1.75, 21.0, 45.5), (2.0, 24.0, 52.0)]
        {
            let (p, r) = dot_snapped(0, s);
            assert!((r * 2.0 * s - d).abs() < 1e-4, "diameter at {s}");
            assert!((p.x * s - c).abs() < 1e-4 && (p.y * s - c).abs() < 1e-4, "centre at {s}");
        }
    }

    #[test]
    fn mouse_targets_follow_the_design() {
        if cfg!(windows) {
            for (c, x) in [(Control::Minimize, 782.0), (Control::Zoom, 828.0), (Control::Close, 874.0)] {
                let r = control_target(c, 920.0, M);
                assert_eq!(r, Rect::new(x, 0.0, 46.0, 36.0));
                assert_eq!(hit_test(r.center(), SIZE, M), Hit::Control(c));
            }
            assert_eq!(gear_target(920.0, false), Rect::new(0.0, 0.0, 46.0, 36.0));
            return;
        }
        // Cells as wide as the pitch, outer ones 8 further out, y 9-43.
        assert_eq!(dot_target(0, M), Rect::new(8.0, 9.0, 28.0, 34.0));
        assert_eq!(dot_target(1, M), Rect::new(36.0, 9.0, 20.0, 34.0));
        assert_eq!(dot_target(2, M), Rect::new(56.0, 9.0, 28.0, 34.0));
        assert_eq!(gear_target(920.0, false), Rect::new(873.0, 6.0, 40.0, 40.0));
        // No target meets the 6 px resize band.
        for r in [dot_target(0, M), dot_target(2, M), gear_target(920.0, false)] {
            assert!(r.x >= 6.0 && r.y >= 6.0 && r.right() <= 914.0, "{r:?}");
        }
    }

    #[test]
    fn touch_targets_are_44_tall_and_win_over_the_band() {
        let t = touch(16.0);
        for i in 0..3 {
            let r = dot_target(i, t);
            assert_eq!((r.y, r.h), (4.0, 44.0));
            assert!(r.w >= 28.0);
        }
        assert_eq!(gear_target(920.0, true).h, 44.0);
        let x = control_target(Control::Close, 920.0, t).center().x;
        // Inside the 12 px band, over a dot: the dot wins in touch posture.
        assert_eq!(hit_test(Point::new(x, 4.0), SIZE, t), Hit::Control(Control::Close));
        assert_eq!(hit_test(Point::new(x, 4.0), SIZE, M), Hit::Resize(ResizeDir::North));
        assert_eq!(hit_test(Point::new(400.0, 8.0), SIZE, t), Hit::Resize(ResizeDir::North));
        assert_eq!(hit_test(Point::new(400.0, 40.0), SIZE, t), Hit::DragStrip, "44 px strip");
        assert_eq!(hit_test(Point::new(400.0, M.strip_height()), SIZE, M), Hit::Content);
        assert_eq!(hit_test(Point::new(2.0, 320.0), SIZE, t), Hit::Resize(ResizeDir::SouthWest), "corners 24");
        assert_eq!(hit_test(Point::new(2.0, 320.0), SIZE, M), Hit::Resize(ResizeDir::West));
    }

    #[test]
    fn hit_testing_priorities() {
        assert_eq!(hit_test(Point::new(2.0, 100.0), SIZE, M), Hit::Resize(ResizeDir::West));
        assert_eq!(hit_test(Point::new(2.0, 2.0), SIZE, M), Hit::Resize(ResizeDir::NorthWest));
        assert_eq!(hit_test(Point::new(918.0, 334.0), SIZE, M), Hit::Resize(ResizeDir::SouthEast));
        let max = HitParams::new(WindowMode::Maximized, false, 8.0);
        assert_eq!(hit_test(Point::new(2.0, 100.0), SIZE, max), Hit::Content);
        assert_eq!(hit_test(control_target(Control::Close, SIZE.0, M).center(), SIZE, M), Hit::Control(Control::Close));
        assert_eq!(hit_test(control_target(Control::Zoom, SIZE.0, M).center(), SIZE, M), Hit::Control(Control::Zoom));
        assert_eq!(hit_test(gear_center(920.0), SIZE, M), Hit::Gear);
        assert_eq!(hit_test(Point::new(400.0, 20.0), SIZE, M), Hit::DragStrip);
        assert_eq!(hit_test(Point::new(400.0, 200.0), SIZE, M), Hit::Content);
        assert_eq!(hit_test(Point::new(-1.0, 200.0), SIZE, M), Hit::Outside);
        // Below 160 × 64 the controls are gone; the strip remains.
        assert_eq!(hit_test(dot_center(0), (150.0, 60.0), M), Hit::DragStrip);
    }

    #[test]
    fn nc_codes_turn_on_native_window_management() {
        let code = |p: Point, mode| nc_code(hit_test(p, SIZE, HitParams::new(mode, false, 8.0)), mode);
        let n = WindowMode::Normal;
        assert_eq!(code(control_target(Control::Close, SIZE.0, M).center(), n), nc::HTCLOSE);
        assert_eq!(code(control_target(Control::Minimize, SIZE.0, M).center(), n), nc::HTMINBUTTON);
        assert_eq!(
            code(control_target(Control::Zoom, SIZE.0, M).center(), n),
            nc::HTMAXBUTTON,
            "Snap Layouts flyout on the maximize button"
        );
        assert_eq!(code(gear_center(920.0), n), nc::HTCLIENT);
        assert_eq!(code(Point::new(400.0, 20.0), n), nc::HTCAPTION);
        assert_eq!(code(Point::new(400.0, 20.0), WindowMode::Maximized), nc::HTCAPTION, "drag-down restore");
        assert_eq!(code(Point::new(400.0, 20.0), WindowMode::FullScreen), nc::HTCLIENT);
        assert_eq!(
            code(control_target(Control::Zoom, SIZE.0, M).center(), WindowMode::FullScreen),
            nc::HTCLIENT,
            "the zoom dot exits client-side"
        );
        assert_eq!(code(Point::new(400.0, 200.0), n), nc::HTCLIENT);
        assert_eq!(code(Point::new(2.0, 2.0), n), nc::HTTOPLEFT);
        assert_eq!(code(Point::new(400.0, 335.0), n), nc::HTBOTTOM);
        assert_eq!(code(Point::new(400.0, 335.0), WindowMode::Maximized), nc::HTCLIENT);
        assert!(nc::is_dot(nc::HTMAXBUTTON) && !nc::is_dot(nc::HTCAPTION));
    }

    #[test]
    fn touch_posture_springs_the_gap() {
        let mut c = Chrome::new();
        c.set_touch(true);
        assert!(c.is_animating(0.0));
        for _ in 0..240 {
            c.step(1.0 / 120.0, false);
        }
        assert!((c.gap() - 16.0).abs() < 0.02 && !c.is_animating(10.0));
        c.set_touch(false);
        c.step(1.0 / 120.0, true);
        assert_eq!(c.gap(), 8.0, "reduced motion jumps");
    }

    #[test]
    fn gear_rotates_to_sixty_degrees_on_the_structure_spring() {
        let mut c = Chrome::new();
        c.set_gear_open(true);
        let mut t = 0.0;
        while t < 1.0 {
            c.step(1.0 / 120.0, false);
            t += 1.0 / 120.0;
        }
        assert!((c.gear_rotation() - 60.0).abs() < 0.1);
        assert!(!c.is_animating(10.0));
        c.set_gear_open(false);
        c.step(1.0 / 120.0, true);
        assert_eq!(c.gear_rotation(), 0.0);
    }
}
