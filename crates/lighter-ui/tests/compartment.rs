//! The configuration compartment driven through the `Ui` as a user and an
//! assistive tool would: renders 09-12 at 920 × 336 @1x/@2x and at responsive sizes on the
//! GPU, the global scope on the CPU rasteriser against the GPU, and the CPU cost of opening
//! each scope. Set `LIGHTER_UI_SHOTS=<dir>` for PNGs (`c_<state>[@<s>x]`); run the cost test
//! with `--release -- --nocapture` for numbers that mean something.

mod common;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use accesskit::{Action, ActionData, ActionRequest, Node, NodeId, Role, Toggled, TreeId};
use codec_images::FORMAT;
use codec_images::svg::{PATHS, PRECISION};
use common::{FixtureBackend, FixtureState, Harness, Image, million, mixed_session};
use lighter_plugin_sdk::common::{self as params, shell};
use lighter_ui::backend::{
    About, Backend, BackendError, BackendEvent, BackendStatus, CancelTarget, CodecSummary, FileIndex, FileInfo,
    GlobalTab, GroupSummary, Origin, ParamDef, ParamKind, ParamValue, Scope, Setting, Submission, SurfaceData, Totals,
    Waker,
};
use lighter_ui::cells::{Cell, CellMirror};
use lighter_ui::layout::compartment::WindowMode;
use lighter_ui::layout::{Point, Rect, Tier};
use lighter_ui::raster::Raster;
use lighter_ui::render::{OFFSCREEN_FORMAT, Offscreen, Renderer, wait_idle};
use lighter_ui::scene::{Scene, WindowShape};
use lighter_ui::text::TextSystem;
use lighter_ui::theme::{color, geometry};
use lighter_ui::ui::{Command, Key, Modifiers, Ui, UiOptions, a11y};

const SIZE: (f32, f32) = (920.0, 336.0);
/// A 1080p monitor's work area; windows open with their top at 300 so the compartment grows
/// down.
const WORK: Rect = Rect::new(0.0, 0.0, 1920.0, 1032.0);
const TOP: f32 = 300.0;

// -------------------------------------------------------------------------------------------
// Compact fixtures for the original design and full image defaults in engine order.

const DPI: ParamDef =
    ParamDef::new("dpi", "DPI", ParamKind::Number { min: 36.0, max: 600.0, step: 1.0, default: 150.0, unit: "" });
const GLOBAL_IMAGES: &[ParamDef] = &[
    params::INTENSITY,
    params::MAX_SIZE,
    params::OUTPUT,
    params::METADATA,
    FORMAT,
    codec_images::RESIZE,
    codec_images::RESIZE_PERCENT,
    codec_images::RESIZE_WIDTH,
    codec_images::RESIZE_HEIGHT,
    codec_images::SMALLER_ONLY,
    PRECISION,
    PATHS,
];

const IMAGES: &[ParamDef] = &[params::INTENSITY, params::MAX_SIZE, FORMAT, params::METADATA];
const DOCS: &[ParamDef] = &[params::INTENSITY, DPI, params::MAX_SIZE, params::METADATA];
const SVG: &[ParamDef] = &[PRECISION, PATHS, params::METADATA];

// -------------------------------------------------------------------------------------------
// A settings store over the fixture session

struct Codec {
    id: String,
    name: String,
    group: u8,
    /// Sorted file indices.
    files: Vec<FileIndex>,
}

#[derive(Default)]
struct Store {
    outputs: HashMap<FileIndex, std::path::PathBuf>,
    values: HashMap<(String, &'static str), ParamValue>,
    generation: u64,
}

/// [`FixtureBackend`] plus the engine's settings cascade: file → type → group → global group →
/// global → default.
struct Configured {
    inner: FixtureBackend,
    codecs: Rc<Vec<Codec>>,
    /// Codec of each file (index into `codecs`).
    codec_of: Rc<Vec<u16>>,
    store: Rc<RefCell<Store>>,
}

impl Configured {
    fn new(state: FixtureState, codecs: Vec<Codec>) -> Configured {
        let n = state.files.len().max(state.cells.len());
        let mut codec_of = vec![0u16; n];
        for (c, codec) in codecs.iter().enumerate() {
            for &f in &codec.files {
                codec_of[f as usize] = c as u16;
            }
        }
        Configured {
            inner: FixtureBackend::new(state),
            codecs: Rc::new(codecs),
            codec_of: Rc::new(codec_of),
            store: Rc::new(RefCell::new(Store { generation: 1, ..Store::default() })),
        }
    }

    fn key(scope: &Scope) -> String {
        format!("{scope:?}")
    }

    fn codec(&self, id: &str) -> Option<&Codec> {
        self.codecs.iter().find(|c| c.id == id)
    }

    fn file_codec(&self, f: FileIndex) -> Option<&Codec> {
        self.codecs.get(*self.codec_of.get(f as usize)? as usize)
    }

    fn group_defs(group: u8) -> &'static [ParamDef] {
        match group {
            0 => IMAGES,
            1 => DOCS,
            _ => params::COMMON,
        }
    }

    fn defs(&self, scope: &Scope) -> &'static [ParamDef] {
        match scope {
            Scope::Shell => shell::SHELL,
            Scope::Performance
            | Scope::Output
            | Scope::Selection { .. }
            | Scope::Global { group: None }
            | Scope::SessionAll => params::COMMON,
            Scope::Global { group: Some(0) } => GLOBAL_IMAGES,
            Scope::Global { group: Some(g) } | Scope::SessionGroup(g) => Configured::group_defs(*g),
            Scope::SessionCodec(c) if c == "svg" => SVG,
            Scope::SessionCodec(c) => self.codec(c).map_or(params::COMMON, |c| Configured::group_defs(c.group)),
            Scope::File(f) => match self.file_codec(*f) {
                Some(c) if c.id == "svg" => SVG,
                Some(c) => Configured::group_defs(c.group),
                None => params::COMMON,
            },
        }
    }

    /// The scopes a value is inherited from, nearest first.
    fn parents(&self, scope: &Scope) -> Vec<Scope> {
        let group = |g: u8| [Scope::SessionGroup(g), Scope::Global { group: Some(g) }, Scope::Global { group: None }];
        match scope {
            Scope::File(f) => match self.file_codec(*f) {
                Some(c) => [Scope::SessionCodec(c.id.clone())].into_iter().chain(group(c.group)).collect(),
                None => vec![Scope::Global { group: None }],
            },
            Scope::SessionCodec(c) => {
                self.codec(c).map_or_else(|| vec![Scope::Global { group: None }], |c| group(c.group).to_vec())
            }
            Scope::SessionGroup(g) => group(*g)[1..].to_vec(),
            Scope::Global { group: Some(_) } | Scope::SessionAll => vec![Scope::Global { group: None }],
            _ => Vec::new(),
        }
    }

    fn get(&self, scope: &Scope, key: &str) -> Option<ParamValue> {
        let k = Configured::key(scope);
        self.store.borrow().values.iter().find(|((s, d), _)| *s == k && *d == key).map(|(_, v)| *v)
    }

    /// The engine marks a file with file-tier overrides in its cell (the tile's 3 px pip).
    fn set_pip(&self, f: FileIndex, pip: bool) {
        let mut state = self.inner.state.borrow_mut();
        let Some(&packed) = state.cells.get(f as usize) else { return };
        let c = Cell(packed);
        state.set_cell(f as usize, Cell::pack(c.group(), c.state(), pip, c.value(), c.luma_hash(), c.decay()));
    }

    fn origin(scope: &Scope) -> Origin {
        match scope {
            Scope::File(_) => Origin::File,
            Scope::SessionAll | Scope::SessionGroup(_) | Scope::SessionCodec(_) => Origin::Session,
            _ => Origin::Global,
        }
    }
}

impl Backend for Configured {
    fn connect(&mut self, waker: Waker) {
        self.inner.connect(waker);
    }
    fn status(&self) -> BackendStatus {
        self.inner.status()
    }
    fn submit(&mut self, submission: Submission) -> Result<(), BackendError> {
        self.inner.submit(submission)
    }
    fn poll(&mut self, events: &mut Vec<BackendEvent>) {
        self.inner.poll(events);
    }
    fn drain_cells(&mut self, mirror: &mut CellMirror) {
        self.inner.drain_cells(mirror);
    }
    fn file(&self, index: FileIndex) -> Option<FileInfo> {
        self.inner.file(index)
    }
    fn output_path(&self, index: FileIndex) -> Option<std::path::PathBuf> {
        self.store.borrow().outputs.get(&index).cloned()
    }

    fn surface(&self, index: FileIndex) -> Option<SurfaceData> {
        self.inner.surface(index)
    }
    fn groups(&self) -> Vec<GroupSummary> {
        // Display names, as the engine's catalog gives them.
        let mut groups = self.inner.groups();
        for g in &mut groups {
            g.name = lighter_ui::theme::group_display_name(g.group).into();
        }
        groups
    }
    fn totals(&self) -> Totals {
        self.inner.totals()
    }
    fn value(&self, scope: &Scope, key: &str) -> Option<(ParamValue, Origin)> {
        self.get(scope, key).map(|v| (v, Configured::origin(scope)))
    }
    fn set_override(&mut self, scope: Scope, key: &str, value: ParamValue) -> Result<(), BackendError> {
        let def = self.defs(&scope).iter().find(|d| d.key == key).ok_or(BackendError::Rejected(key.into()))?;
        let value = def.validate(value).map_err(|e| BackendError::Rejected(e.to_string()))?;
        let mut store = self.store.borrow_mut();
        store.values.insert((Configured::key(&scope), def.key), value);
        store.generation += 1;
        if let Scope::File(f) = scope {
            self.set_pip(f, true);
        }
        Ok(())
    }
    fn set_text(&mut self, scope: Scope, key: &str, text: &str) -> Result<ParamValue, BackendError> {
        let def = *self.defs(&scope).iter().find(|d| d.key == key).ok_or(BackendError::Rejected(key.into()))?;
        let value = def.parse(text).map_err(|e| BackendError::Rejected(e.to_string()))?;
        self.set_override(scope, key, value)?;
        Ok(value)
    }
    fn reset(&mut self, scope: Scope) -> Result<(), BackendError> {
        let mut store = self.store.borrow_mut();
        if scope == Scope::SessionAll {
            store.values.retain(|(s, _), _| !s.starts_with("Session"));
        } else {
            let key = Configured::key(&scope);
            store.values.retain(|(s, _), _| *s != key);
        }
        store.generation += 1;
        if let Scope::File(f) = scope {
            self.set_pip(f, false);
        }
        Ok(())
    }
    fn apply(&mut self, _scope: Scope) -> Result<(), BackendError> {
        Ok(())
    }
    fn undo(&mut self) -> Result<(), BackendError> {
        self.inner.undo()
    }
    fn redo(&mut self) -> Result<(), BackendError> {
        self.inner.redo()
    }
    fn cancel(&mut self, target: CancelTarget) -> Result<(), BackendError> {
        self.inner.cancel(target)
    }
    fn remove(&mut self, files: &[FileIndex]) -> Result<(), BackendError> {
        self.inner.remove(files)
    }
    fn settings_generation(&self) -> u64 {
        self.store.borrow().generation
    }
    fn global_tabs(&self) -> Vec<GlobalTab> {
        let mut tabs: Vec<GlobalTab> = (0..5u8)
            .map(|g| GlobalTab {
                label: lighter_ui::theme::group_display_name(g).into(),
                scope: Some(Scope::Global { group: Some(g) }),
            })
            .collect();
        tabs.push(GlobalTab { label: "Output".into(), scope: Some(Scope::Output) });
        tabs.push(GlobalTab { label: "Shell".into(), scope: Some(Scope::Shell) });
        tabs.push(GlobalTab { label: "About".into(), scope: None });
        tabs
    }
    fn settings(&self, scope: &Scope) -> Vec<Setting> {
        let parents = self.parents(scope);
        self.defs(scope)
            .iter()
            .map(|def| {
                if let Some(v) = self.get(scope, def.key) {
                    return Setting {
                        def: *def,
                        value: v,
                        origin: Configured::origin(scope),
                        explicit: true,
                        mixed: false,
                        display_override: None,
                    };
                }
                let inherited = parents.iter().find_map(|p| self.get(p, def.key).map(|v| (v, Configured::origin(p))));
                let (value, origin) = inherited.unwrap_or((def.default_value(), Origin::Default));
                Setting { def: *def, value, origin, explicit: false, mixed: false, display_override: None }
            })
            .collect()
    }
    fn has_overrides(&self, scope: &Scope) -> bool {
        let key = Configured::key(scope);
        let all = *scope == Scope::SessionAll;
        self.store.borrow().values.keys().any(|(s, _)| *s == key || (all && s.starts_with("Session")))
    }
    fn codecs(&self) -> Vec<CodecSummary> {
        let mut out: Vec<CodecSummary> = self
            .codecs
            .iter()
            .map(|c| CodecSummary {
                id: c.id.clone(),
                name: c.name.clone(),
                group: c.group,
                files: c.files.len() as u64,
                bytes: c.files.len() as u64 * 400_000,
            })
            .collect();
        out.sort_by(|a, b| b.files.cmp(&a.files).then_with(|| a.name.cmp(&b.name)));
        out
    }
    fn file_names(&self, first: FileIndex, count: u32) -> Vec<String> {
        (first..first.saturating_add(count)).map_while(|i| self.inner.file(i).map(|f| f.name)).collect()
    }
    fn codec_members(&self, codec: &str, first: FileIndex, count: u32) -> Vec<FileIndex> {
        let Some(c) = self.codec(codec) else { return Vec::new() };
        let end = first.saturating_add(count);
        let from = c.files.partition_point(|&f| f < first);
        let to = c.files.partition_point(|&f| f < end);
        c.files[from..to].to_vec()
    }
    fn about(&self) -> About {
        About {
            version: "1.0.0".into(),
            target: "x86_64-pc-windows-msvc".into(),
            os: "Windows 11 26300".into(),
            license: "MIT or Apache-2.0".into(),
            notices: Some("THIRD_PARTY_NOTICES.txt".into()),
            settings_file: Some("config.toml".into()),
            releases: "https://github.com/lighter/lighter/releases".into(),
        }
    }
}

/// Codecs from the fixture's file extensions (`mixed_session`), in file order.
fn codecs_by_extension(state: &FixtureState) -> Vec<Codec> {
    let mut codecs: Vec<Codec> = Vec::new();
    for (i, f) in state.files.iter().enumerate() {
        let ext = f.name.rsplit('.').next().unwrap_or_default().to_lowercase();
        match codecs.iter_mut().find(|c| c.id == ext) {
            Some(c) => c.files.push(i as FileIndex),
            None => {
                codecs.push(Codec { name: ext.to_uppercase(), id: ext, group: f.group, files: vec![i as FileIndex] })
            }
        }
    }
    codecs
}

/// Render 11's session: 100 types, PNG 4,210 · PDF 1,840 · MP4 920 · SVG 42 · WAV 18 and 95
/// smaller ones over the five groups, each type's files contiguous inside its group's band.
fn hundred_types() -> (FixtureState, Vec<Codec>) {
    let mut types: Vec<(String, String, u8, u32)> = vec![
        ("png".into(), "PNG".into(), 0, 4_210),
        ("svg".into(), "SVG".into(), 0, 42),
        ("pdf".into(), "PDF".into(), 1, 1_840),
        ("mp4".into(), "MP4".into(), 2, 920),
        ("wav".into(), "WAV".into(), 3, 18),
    ];
    for k in 0..95u32 {
        let group = (k % 5) as u8;
        types.push((format!("t{k:02}"), format!("T{k:02}"), group, 17 - k % 16));
    }
    types.sort_by_key(|t| t.2);
    let mut groups: Vec<(u8, usize)> = Vec::new();
    let mut codecs = Vec::new();
    let mut next = 0u32;
    for (id, name, group, count) in types {
        match groups.last_mut() {
            Some(g) if g.0 == group => g.1 += count as usize,
            _ => groups.push((group, count as usize)),
        }
        codecs.push(Codec { id, name, group, files: (next..next + count).collect() });
        next += count;
    }
    (million(&groups, 0.82), codecs)
}

// -------------------------------------------------------------------------------------------
// Driving the Ui

struct Run {
    h: Harness,
    scale: f32,
    store: Rc<RefCell<Store>>,
}

impl Run {
    /// A settled window at `size` (top at [`TOP`]) on `state`; `None` without a GPU.
    fn new(state: FixtureState, codecs: Vec<Codec>, size: (f32, f32), scale: f32) -> Option<Run> {
        let backend = Configured::new(state, codecs);
        let store = backend.store.clone();
        let mut h = Harness::new(Box::new(backend), size, scale)?;
        h.ui.set_placement(Some(Point::new(100.0, TOP)), Some(WORK));
        let mut run = Run { h, scale, store };
        run.step(1.0);
        Some(run)
    }

    /// Advances `dt` seconds in 120 Hz frames, answering every frame request as the window
    /// system would (the compartment grows the window).
    fn step(&mut self, dt: f64) {
        let to = self.h.now + dt;
        while self.h.now + 1e-9 < to {
            self.h.now = (self.h.now + 1.0 / 120.0).min(to);
            self.frame();
        }
    }

    fn frame(&mut self) {
        let h = &mut self.h;
        h.ui.update(h.now);
        if let Some(r) = h.ui.take_frame_request() {
            h.ui.set_placement(Some(Point::new(r.x, r.y)), Some(WORK));
            self.resize((r.w, r.h));
        }
        let h = &mut self.h;
        h.ui.build(&mut h.scene, h.size_px);
    }

    fn resize(&mut self, size: (f32, f32)) {
        let h = &mut self.h;
        h.ui.set_size(size, self.scale);
        let px = ((size.0 * self.scale).round() as u32, (size.1 * self.scale).round() as u32);
        h.resize(px);
    }

    fn click(&mut self, p: Point) {
        self.h.ui.pointer_moved(p);
        self.h.ui.primary_button(true);
        self.step(1.0 / 60.0);
        self.h.ui.primary_button(false);
        self.step(0.6);
    }

    fn key(&mut self, key: Key, ctrl: bool) {
        self.h.ui.set_modifiers(Modifiers { ctrl, ..Modifiers::default() });
        self.h.ui.key(key, true);
        self.h.ui.key(key, false);
        self.h.ui.set_modifiers(Modifiers::default());
        self.step(1.0 / 60.0);
    }

    fn type_text(&mut self, text: &str) {
        self.h.ui.text_input(text);
        self.step(1.0 / 60.0);
    }

    fn act(&mut self, id: NodeId, action: Action, data: Option<ActionData>) {
        self.h.ui.accessibility_action(&ActionRequest { action, target_tree: TreeId::ROOT, target_node: id, data });
        self.step(0.6);
    }

    fn nodes(&mut self) -> Vec<(NodeId, Node)> {
        self.h.ui.accessibility_tree().nodes
    }

    /// The first node whose label satisfies `pred`.
    fn find(&mut self, pred: impl Fn(&str) -> bool) -> Option<(NodeId, Node)> {
        self.nodes().into_iter().find(|(_, n)| name(n).is_some_and(&pred))
    }

    fn labelled(&mut self, label: &str) -> (NodeId, Node) {
        self.find(|l| l == label).unwrap_or_else(|| panic!("no node labelled {label:?}: {:?}", self.labels()))
    }

    fn labels(&mut self) -> Vec<String> {
        self.nodes().iter().filter_map(|(_, n)| name(n).map(str::to_owned)).collect()
    }

    /// A node's bounds in logical px.
    fn rect(&self, n: &Node) -> Rect {
        let b = n.bounds().expect("bounds");
        let s = f64::from(self.scale);
        Rect::new((b.x0 / s) as f32, (b.y0 / s) as f32, ((b.x1 - b.x0) / s) as f32, ((b.y1 - b.y0) / s) as f32)
    }

    fn center(&self, n: &Node) -> Point {
        let r = self.rect(n);
        Point::new(r.x + r.w * 0.5, r.y + r.h * 0.5)
    }

    fn render(&mut self, name: &str) -> Image {
        let img = self.h.render();
        img.save(&format!("c_{name}@{}x", self.scale));
        img
    }

    /// A tooltip must draw outside the hovered control, including on a disabled field.
    fn hover_help(&mut self, node: &Node, name: &str) {
        let rect = self.rect(node);
        self.h.ui.pointer_moved(Point::new(100.0, 100.0));
        self.step(0.3);
        let before = self.h.render();
        self.h.ui.pointer_moved(Point::new(rect.x + 4.0, rect.y + rect.h * 0.5));
        self.step(0.3);
        let after = self.render(name);
        let bottom = ((rect.y - 20.0) * self.scale) as u32;
        let top = bottom.saturating_sub((120.0 * self.scale) as u32);
        let changed = (top..bottom)
            .flat_map(|y| (0..after.width).map(move |x| (x, y)))
            .filter(|&(x, y)| !close(before.rgb(x, y), after.rgb(x, y), 12))
            .count();
        assert!(changed > 250, "{name}: missing help over the control ({changed} changed pixels)");
    }

    /// Every compartment node lies inside the compartment and the window.
    fn assert_contained(&mut self, ctx: &str) {
        let area = self.h.ui.compartment_rect().expect("compartment open");
        let (w, h) = self.h.ui.size();
        let compartment = self.nodes().into_iter().find(|(id, _)| *id == a11y::COMPARTMENT).expect("compartment node");
        let kids: Vec<NodeId> = compartment.1.children().to_vec();
        for (id, n) in self.nodes() {
            if !kids.contains(&id) || n.bounds().is_none() {
                continue;
            }
            let r = self.rect(&n);
            let label = n.label().unwrap_or_default().to_owned();
            assert!(
                r.x >= area.x - 0.5 && r.right() <= area.right().min(w) + 0.5,
                "{ctx}: {label:?} {r:?} leaves the compartment {area:?} horizontally"
            );
            assert!(
                r.y >= area.y - 0.5 && r.bottom() <= area.bottom().min(h) + 0.5,
                "{ctx}: {label:?} {r:?} leaves the compartment {area:?} vertically"
            );
        }
    }
}

/// The name a screen reader reads: a label's text is its value.
fn name(n: &Node) -> Option<&str> {
    if n.role() == Role::Label { n.value() } else { n.label() }
}

fn luma(p: [u8; 3]) -> f32 {
    0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2])
}

/// Mean luma of a logical rect.
fn mean(img: &Image, r: Rect, scale: f32) -> f32 {
    let (x0, y0) = ((r.x * scale) as u32, (r.y * scale) as u32);
    let (x1, y1) = (((r.right() * scale) as u32).min(img.width), ((r.bottom() * scale) as u32).min(img.height));
    let mut sum = 0.0f32;
    let mut n = 0.0f32;
    for y in y0..y1 {
        for x in x0..x1 {
            sum += luma(img.rgb(x, y));
            n += 1.0;
        }
    }
    sum / n.max(1.0)
}

/// Brightest luma in a logical rect.
fn peak(img: &Image, r: Rect, scale: f32) -> f32 {
    let (x0, y0) = ((r.x * scale).floor() as u32, (r.y * scale).floor() as u32);
    let (x1, y1) =
        (((r.right() * scale).ceil() as u32).min(img.width), ((r.bottom() * scale).ceil() as u32).min(img.height));
    (y0..y1).flat_map(|y| (x0..x1).map(move |x| (x, y))).map(|(x, y)| luma(img.rgb(x, y))).fold(0.0, f32::max)
}

fn rgb8(c: lighter_ui::theme::Rgba) -> [u8; 3] {
    [(c.r * 255.0).round() as u8, (c.g * 255.0).round() as u8, (c.b * 255.0).round() as u8]
}

fn close(a: [u8; 3], b: [u8; 3], tol: u8) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= tol)
}

// -------------------------------------------------------------------------------------------
// Render 09: SESSION · DOCS

#[test]
fn session_scope_matches_render_09() {
    for scale in [1.0f32, 2.0] {
        let Some(mut r) = Run::new(million(&[(0, 500), (1, 100)], 0.82), Vec::new(), SIZE, scale) else { return };
        assert_eq!(r.h.ui.tier(), Tier::Grouped);
        let before = r.render("09_before");
        let (_, docs) = r.find(|l| l.starts_with("100 Docs")).expect("docs band");
        let (_, images) = r.find(|l| l.starts_with("500 Images")).expect("images band");
        let (docs_rect, images_rect) = (r.rect(&docs), r.rect(&images));
        r.click(r.center(&docs));
        assert_eq!(r.h.ui.size(), (920.0, 420.0), "the window grows by the 84 of render 09");
        assert_eq!(r.h.ui.slab_rect(), Rect::new(0.0, 0.0, 920.0, 336.0), "the slab keeps its size");
        let (_, group) = r.labelled("SESSION \u{b7} Docs (100)");
        assert_eq!(group.role(), Role::Group);
        let (_, reset) = r.labelled("Reset");
        assert!(reset.is_disabled(), "nothing is overridden yet");
        let labels = r.labels();
        for l in ["INTENSITY", "DPI", "MAX SIZE", "METADATA"] {
            assert!(labels.iter().any(|x| x == l), "{l} in {labels:?}");
        }
        r.assert_contained("09");
        let img = r.render("09_session_docs");

        // The images band dims to 0.35 over the canvas; the docs band keeps its light.
        let inset = |b: Rect| Rect::new(b.x + 8.0, b.y + 40.0, b.w - 16.0, b.h - 80.0);
        let canvas = luma(rgb8(color::CANVAS_BASE));
        let (b_img, a_img) = (mean(&before, inset(images_rect), scale), mean(&img, inset(images_rect), scale));
        let (b_doc, a_doc) = (mean(&before, inset(docs_rect), scale), mean(&img, inset(docs_rect), scale));
        let kept = (a_img - canvas) / (b_img - canvas).max(1e-3);
        assert!((0.25..0.5).contains(&kept), "images band keeps {kept:.2} of its light (0.35)");
        assert!((a_doc - b_doc).abs() < 1.5, "docs band {b_doc:.1} → {a_doc:.1}");
        // The 1 px underline at the docs band's bottom, grown out from its centre.
        let underline = Rect::new(docs_rect.x + docs_rect.w * 0.5 - 4.0, docs_rect.bottom() - 1.0, 8.0, 1.0);
        assert!(peak(&img, underline, scale) > 200.0, "underline at the band bottom");
        // Header, button and values are drawn: muted Reset, primary-ish header text.
        let header = Rect::new(20.0, 336.0 + 20.0, 140.0, 18.0);
        assert!(peak(&img, header, scale) > 180.0, "header text");
    }
}

#[test]
fn session_overrides_mark_values_and_enable_reset() {
    let scale = 1.0;
    let Some(mut r) = Run::new(million(&[(0, 500), (1, 100)], 0.82), Vec::new(), SIZE, scale) else { return };
    let (docs_id, _) = r.find(|l| l.starts_with("100 Docs")).expect("docs band");
    // Assistive tools open the band's settings as a click does.
    r.act(docs_id, Action::Click, None);
    assert!(r.find(|l| l == "SESSION \u{b7} Docs (100)").is_some());
    // DPI by typing: click the value, type, Enter.
    let (_, dpi) = r.labelled("DPI");
    assert_eq!(dpi.role(), Role::SpinButton);
    assert_eq!(dpi.value(), Some("150"));
    r.click(r.center(&dpi));
    assert!(r.h.ui.text_field().is_some_and(|f| f.numeric), "click-to-type opens a numeric field");
    for _ in 0..3 {
        r.key(Key::Backspace, false);
    }
    r.type_text("300");
    r.key(Key::Enter, false);
    assert_eq!(r.labelled("DPI").1.value(), Some("300"));
    let docs = Scope::SessionGroup(1);
    assert_eq!(
        r.store.borrow().values.get(&(format!("{docs:?}"), "dpi")),
        Some(&ParamValue::Number(300.0)),
        "the backend has the override"
    );
    let (_, reset) = r.labelled("Reset");
    assert!(!reset.is_disabled());
    assert!(r.labelled("DPI").1.description().is_some_and(|d| d.ends_with("set here")));
    // INTENSITY is the session's strip: choosing Aggressive sets it.
    let (aggressive_id, aggressive) = r.labelled("Aggressive");
    assert_eq!(aggressive.role(), Role::RadioButton);
    assert_eq!(aggressive.toggled(), Some(Toggled::False));
    r.click(r.center(&aggressive));
    assert_eq!(r.nodes().into_iter().find(|(id, _)| *id == aggressive_id).unwrap().1.toggled(), Some(Toggled::True));
    r.render("09_session_docs_overridden");
    // Reset clears the group's overrides.
    let (reset_id, _) = r.labelled("Reset");
    r.act(reset_id, Action::Click, None);
    assert_eq!(r.labelled("DPI").1.value(), Some("150"));
    assert!(r.labelled("Reset").1.is_disabled());
    // Esc collapses the compartment and the window returns to its frame.
    r.key(Key::Escape, false);
    r.step(1.0);
    assert!(r.h.ui.compartment_rect().is_none());
    assert_eq!(r.h.ui.size(), SIZE);
}

// -------------------------------------------------------------------------------------------
// Render 10: FILE · one file, MAX SIZE 1 MB

#[test]
fn selected_file_and_overflow_menu_use_independent_paths() {
    use lighter_ui::ui::UiAction;
    use std::path::Path;

    let input = Path::new("sample").join("facade_01.png");
    let output = Path::new("sample").join("facade_01.min-2.webp");
    for width in [920.0, 420.0] {
        let mut state = mixed_session(2, 2, 0, 0);
        state.files[1].path = Some(input.clone());
        let codecs = codecs_by_extension(&state);
        let Some(mut r) = Run::new(state, codecs, (width, 336.0), 1.0) else { return };
        r.store.borrow_mut().outputs.insert(1, output.clone());
        let (_, tile) = r.find(|l| l.starts_with("facade_01.png")).expect("tile");
        r.click(r.center(&tile));
        r.h.ui.pointer_left();
        r.step(0.5);
        r.assert_contained("paired file controls");
        r.render(&format!("10_paired_files_{width}"));
        for (label, path) in [
            ("Open original", &input),
            ("Show original in folder", &input),
            ("Copy original path", &input),
            ("Open result", &output),
            ("Show in folder", &output),
            ("Copy path", &output),
        ] {
            if !matches!(label, "Open result" | "Show in folder") {
                assert!(r.find(|name| name == label).is_none());
                let (_, menu) = r.labelled("More file actions");
                r.click(r.center(&menu));
                if label == "Open original" {
                    r.h.ui.pointer_left();
                    r.step(0.2);
                    r.assert_contained("file action menu");
                    r.render(&format!("10_file_menu_{width}"));
                }
            }
            let (_, node) = r.labelled(label);
            r.h.ui.take_actions();
            r.click(r.center(&node));
            let actions = r.h.ui.take_actions();
            assert!(
                actions.iter().any(|a| match a {
                    UiAction::OpenFile(p) => label.starts_with("Open") && p == path,
                    UiAction::Reveal(p) => label.starts_with("Show") && p == path,
                    UiAction::CopyText(t) => label.starts_with("Copy") && Path::new(t) == path,
                    _ => false,
                }),
                "{label} at {width}: {actions:?}"
            );
        }
    }
}

#[test]
fn file_scope_shows_selected_summary_and_categories() {
    for scale in [1.0f32, 2.0] {
        let state = mixed_session(24, 17, 2, 42);
        let codecs = codecs_by_extension(&state);
        let Some(mut r) = Run::new(state, codecs, SIZE, scale) else { return };
        assert_eq!(r.h.ui.tier(), Tier::GridWrap);
        let (_, tile) = r.find(|l| l.starts_with("facade_01.png")).expect("tile");
        let tile_rect = r.rect(&tile);
        r.click(r.center(&tile));
        let (w, h) = r.h.ui.size();
        assert_eq!(w, 920.);
        assert!(h > SIZE.1 && h <= 840., "the file compartment grows below the slab");
        r.labelled("Compress");
        r.labelled("FILE \u{b7} facade_01.png");
        let (_, inherit) = r.labelled("Inherit");
        assert!(inherit.is_disabled());
        // File scope: no strips, every enum cycles.
        assert!(r.nodes().iter().all(|(_, n)| n.role() != Role::RadioGroup), "file scope has no strips");
        let (_, max_size) = r.labelled("MAX SIZE");
        assert_eq!(max_size.value(), Some("Off"));
        // 1 MB through the accessibility value, as a screen reader's edit field sets it.
        let (id, _) = r.labelled("MAX SIZE");
        r.act(id, Action::SetValue, Some(ActionData::Value("1 MB".into())));
        assert_eq!(r.labelled("MAX SIZE").1.value(), Some("1 MB"));
        assert!(!r.labelled("Inherit").1.is_disabled());
        r.step(0.5);
        r.assert_contained("10");
        let img = r.render("10_file_override_1mb");

        // The selected tile's 1 px primary frame and its override pip.
        let frame = Rect::new(tile_rect.x + tile_rect.w * 0.5 - 4.0, tile_rect.y, 8.0, 3.0);
        assert!(peak(&img, frame, scale) > 200.0, "selected tile frame");
        let pip = Rect::new(
            tile_rect.right() - geometry::OVERRIDE_PIP_CENTER.0 - 1.0,
            tile_rect.y + geometry::OVERRIDE_PIP_CENTER.1 - 1.0,
            2.0,
            2.0,
        );
        assert!(peak(&img, pip, scale) > 200.0, "override pip");
        // The explicit value is primary with its marker; inherited values are muted.
        let (_, intensity) = r.labelled("INTENSITY");
        assert_eq!(intensity.value(), Some("Balanced"));
        let max_size = r.labelled("MAX SIZE").1;
        let max_peak = peak(&img, r.rect(&max_size), scale);
        let intensity_peak = peak(&img, r.rect(&intensity), scale);
        assert!(max_peak > 220.0 && intensity_peak < 160.0, "primary {max_peak} vs muted {intensity_peak}");
    }
}

#[test]
fn arrows_move_the_selected_tile_and_a_click_on_the_rest_collapses() {
    let state = mixed_session(24, 17, 2, 42);
    let codecs = codecs_by_extension(&state);
    let Some(mut r) = Run::new(state, codecs, SIZE, 1.0) else { return };
    let (_, tile) = r.find(|l| l.starts_with("facade_01.png")).expect("tile");
    r.click(r.center(&tile));
    r.labelled("FILE \u{b7} facade_01.png");
    r.key(Key::Right, false);
    r.step(0.3);
    r.labelled("FILE \u{b7} facade_02.pdf");
    // A click on a dimmed tile collapses the compartment.
    let (_, other) = r.find(|l| l.starts_with("facade_09.png")).expect("tile");
    r.click(r.center(&other));
    r.step(1.0);
    assert!(r.h.ui.compartment_rect().is_none());
    assert_eq!(r.h.ui.size(), SIZE);
    // Assistive tools expand a tile into its settings and collapse it again.
    let (id, tile) = r.find(|l| l.starts_with("facade_03.webp")).expect("tile");
    assert_eq!(tile.is_expanded(), Some(false));
    r.act(id, Action::Expand, None);
    r.labelled("FILE \u{b7} facade_03.webp");
    assert_eq!(r.nodes().into_iter().find(|(n, _)| *n == id).unwrap().1.is_expanded(), Some(true));
    r.act(id, Action::Collapse, None);
    r.step(1.0);
    assert!(r.h.ui.compartment_rect().is_none());
    // The list of files expands into the whole session's settings, as Ctrl+A does.
    let (list, _) = r.find(|l| l == "24 files").expect("file list");
    r.act(list, Action::Expand, None);
    r.labelled("SESSION \u{b7} ALL (24)");
    r.act(list, Action::Collapse, None);
    r.step(1.0);
    assert!(r.h.ui.compartment_rect().is_none());
}

// -------------------------------------------------------------------------------------------
// Render 11: filter row, 100 types, SVG selected

#[test]
fn filter_row_matches_render_11() {
    for scale in [1.0f32, 2.0] {
        let (state, codecs) = hundred_types();
        let total: usize = codecs.iter().map(|c| c.files.len()).sum();
        let Some(mut r) = Run::new(state, codecs, SIZE, scale) else { return };
        assert!(matches!(r.h.ui.tier(), Tier::Grouped | Tier::MicroMosaic), "{:?}", r.h.ui.tier());
        r.key(Key::Char('k'), true);
        r.step(0.6);
        let (_, input) = r.labelled("Filter types and files");
        assert_eq!(input.role(), Role::SearchInput);
        // The drawn placeholder ends in an ellipsis; screen readers get the words.
        let expected =
            format!("Filter 100 types or {} files", lighter_core::format::format_count_grouped(total as u64));
        assert_eq!(input.placeholder(), Some(expected.as_str()));
        // SESSION · ALL's four common parameters, every enum as wide as its widest option, do
        // not fit render 11's one-line row at 920: the filter row sits over the session block.
        assert_eq!(r.h.ui.size(), (920.0, 336.0 + 45.0 + 84.0), "filter scope is 45 + the session height");
        let chips: Vec<String> = r.labels().into_iter().filter(|l| l.ends_with(" files") && l.contains(", ")).collect();
        assert_eq!(
            chips[..5],
            ["PNG, 4,210 files", "PDF, 1,840 files", "MP4, 920 files", "SVG, 42 files", "WAV, 18 files"],
            "top five by count"
        );
        r.labelled("Show 95 more types");
        let (_, svg) = r.labelled("SVG, 42 files");
        r.click(r.center(&svg));
        r.labelled("SESSION \u{b7} SVG (42)");
        r.step(0.6);
        assert_eq!(r.h.ui.size(), (920.0, 336.0 + 84.0), "SVG's row is one line: 45 + 39");
        let labels = r.labels();
        for l in ["PRECISION", "PATHS", "METADATA"] {
            assert!(labels.iter().any(|x| x == l), "{l} in the one-line row: {labels:?}");
        }
        assert!(r.nodes().iter().all(|(_, n)| n.role() != Role::RadioGroup), "the one-line row cycles every enum");
        r.assert_contained("11");
        let img = r.render("11_filter_svg_selected");
        // The SVG sliver is lit: its rim is the brightest thing in the slab.
        let slab = Rect::new(0.0, 0.0, 920.0, 336.0);
        assert!(peak(&img, slab, scale) > 200.0, "lit sliver rim");
        // The rule under the filter row: hairline_3 inset 20.
        let rule_y = 336.0 + 45.0;
        let rule = rgb8(color::HAIRLINE_3);
        let px = img.rgb((460.0 * scale) as u32, (rule_y * scale) as u32);
        let px_above = img.rgb((460.0 * scale) as u32, ((rule_y - 1.0) * scale) as u32);
        assert!(close(px, rule, 3) || close(px_above, rule, 3), "hairline_3 rule at {rule_y}: {px:?}/{px_above:?}");
    }
}

#[test]
fn filter_typing_lights_matches_and_enter_opens_the_file() {
    let (state, codecs) = hundred_types();
    let Some(mut r) = Run::new(state, codecs, SIZE, 1.0) else { return };
    r.key(Key::Char('f'), true);
    assert!(r.h.ui.text_field().is_some_and(|f| !f.numeric), "the filter input takes the typing");
    r.type_text("svg");
    r.step(0.3);
    let chips: Vec<String> = r.labels().into_iter().filter(|l| l.ends_with(" files") && l.contains(", ")).collect();
    assert_eq!(chips, ["SVG, 42 files"], "typing filters the chips");
    r.render("11_filter_typed_svg");
    r.key(Key::Enter, false);
    r.step(0.6);
    r.labelled("SESSION \u{b7} SVG (42)");
    // Esc walks back: the selection, then the filter.
    r.key(Key::Escape, false);
    r.key(Key::Escape, false);
    r.key(Key::Escape, false);
    r.step(1.0);
    assert!(r.h.ui.compartment_rect().is_none(), "Esc closes the filter");
}

// -------------------------------------------------------------------------------------------
// Render 12: GLOBAL DEFAULTS over IDLE

#[test]
fn grouped_image_controls_hold_position_and_show_contextual_help() {
    for width in [960., 1336.] {
        let Some(mut r) = Run::new(FixtureState::default(), Vec::new(), (width, 394.), 1.) else { return };
        r.h.ui.command(Command::Settings);
        r.step(1.);
        let (images, _) = r.labelled("Images");
        r.act(images, Action::Click, None);
        let (resize, _) = r.labelled("Resize");
        r.act(resize, Action::Click, None);
        let initial_size = r.h.ui.size();
        let controls = |r: &mut Run| {
            let nodes = r.nodes();
            ["resize", "resize_percent", "resize_width", "resize_height", "smaller_only"]
                .iter()
                .filter_map(|key| GLOBAL_IMAGES.iter().find(|d| d.key == *key))
                .map(|d| {
                    let (_, node) = nodes.iter().find(|(_, n)| n.label() == Some(d.label)).expect(d.label);
                    (d.key, r.rect(node))
                })
                .collect::<Vec<_>>()
        };
        let before = controls(&mut r);
        for mode in ["Off", "Percent", "Fit", "Crop"] {
            let (_, option) = r.labelled(mode);
            assert_eq!(option.role(), Role::RadioButton);
            r.click(r.center(&option));
            r.h.ui.pointer_moved(Point::new(100., 100.));
            r.step(0.3);
            assert_eq!(controls(&mut r), before, "layout shifted at {width}, {mode}");
            assert_eq!(r.h.ui.size(), initial_size);
            r.assert_contained(mode);
            r.render(&format!("12_images_{width}_{mode}"));
            let (_, scale) = r.nodes().into_iter().find(|(_, n)| n.label() == Some("SCALE")).unwrap();
            assert_eq!(scale.is_disabled(), mode != "Percent");
            if mode == "Off" {
                r.hover_help(&scale, &format!("12_images_{width}_disabled_scale_help"));
            }
        }
        let (advanced, _) = r.labelled("Advanced");
        r.act(advanced, Action::Click, None);
        let (_, precision) = r.labelled("PRECISION");
        assert!(precision.description().unwrap().contains(PRECISION.help));
        r.hover_help(&precision, &format!("12_images_{width}_svg_precision_help"));
    }
}

#[test]
fn global_scope_matches_render_12() {
    for scale in [1.0f32, 2.0] {
        let Some(mut r) = Run::new(FixtureState::default(), Vec::new(), SIZE, scale) else { return };
        r.h.ui.command(Command::Settings);
        r.step(1.0);
        assert!(r.h.ui.size().1 > SIZE.1, "global defaults grows the window");
        let groups =
            r.nodes().into_iter().filter(|(_, n)| n.role() == Role::Group && n.label() == Some("Global defaults"));
        assert_eq!(groups.count(), 1, "the compartment group is named by its header (drawn upper case)");
        let tabs: Vec<String> = r
            .nodes()
            .into_iter()
            .filter(|(_, n)| n.role() == Role::Tab)
            .filter_map(|(_, n)| n.label().map(str::to_owned))
            .collect();
        assert_eq!(
            tabs,
            [
                "Images", "Docs", "Video", "Audio", "Misc", "Output", "Shell", "About", "Compress", "Convert",
                "Resize", "Advanced"
            ]
        );
        assert!(r.find(|l| l == "INTENSITY").is_some() && r.find(|l| l == "MAX SIZE").is_some());
        r.assert_contained("12");
        r.render("12_global_images_compress");
        let (convert, _) = r.labelled("Convert");
        r.act(convert, Action::Click, None);
        assert!(r.find(|l| l == "FORMAT").is_some());
        r.render("12_global_images_convert");
        let (shell_tab, _) = r.labelled("Shell");
        r.act(shell_tab, Action::Click, None);
        assert!(r.find(|l| l == "MODE").is_some() && r.find(|l| l == "SUBMENU").is_some());
        r.render("12_global_shell");
        let (about, _) = r.labelled("About");
        r.act(about, Action::Click, None);
        for l in [
            "Copy version",
            "License: MIT or Apache-2.0",
            "Open third-party notices",
            "Show settings file",
            "Open releases page",
        ] {
            r.labelled(l);
        }
        r.render("12_global_about");
        let (copy, _) = r.labelled("Copy version");
        r.act(copy, Action::Click, None);
        let actions = r.h.ui.take_actions();
        assert!(
            actions.iter().any(|a| matches!(a, lighter_ui::ui::UiAction::CopyText(t) if t.starts_with("Lighter 1.0.0 \u{b7} x86_64-pc-windows-msvc"))),
            "{actions:?}"
        );
        // The gear closes what it opened.
        r.h.ui.command(Command::Settings);
        r.step(1.0);
        assert_eq!(r.h.ui.size(), SIZE);
    }
}

/// The global scope over IDLE is drawn by the CPU rasteriser on GPU-less machines and in the
/// first frame: it must match the GPU frame within one level per channel.
#[test]
fn global_scope_draws_the_same_on_the_cpu() {
    let Ok(gpu) = lighter_ui::render::GpuContext::new() else { return };
    for scale in [1.0f32, 2.0] {
        let options = UiOptions {
            shape: WindowShape::Shader { radius: geometry::CORNER_RADIUS },
            os_border: false,
            reduced_motion: false,
            show_backend_status: false,
        };
        let backend = Box::new(Configured::new(FixtureState::default(), Vec::new()));
        let mut ui = Ui::new(backend, TextSystem::new(), options, Waker::new(|| {}), 0.0);
        ui.set_size(SIZE, scale);
        ui.set_placement(Some(Point::new(100.0, TOP)), Some(WORK));
        let mut scene = Scene::new();
        let mut raster = Raster::new();
        let mut size = SIZE;
        let mut t = 0.0f64;
        while t < 2.0 {
            t += 1.0 / 120.0;
            if (t - 0.5).abs() < 0.004 {
                ui.command(Command::Settings);
            }
            ui.update(t);
            if let Some(r) = ui.take_frame_request() {
                ui.set_placement(Some(Point::new(r.x, r.y)), Some(WORK));
                size = (r.w, r.h);
                ui.set_size(size, scale);
            }
            let px = ((size.0 * scale).round() as u32, (size.1 * scale).round() as u32);
            ui.build(&mut scene, px);
            raster.upload_glyphs(&ui.take_glyph_uploads());
        }
        assert_eq!(size.0, 920.0);
        assert!(size.1 > 336.0);
        let px = scene.size_px;
        let cpu = raster.draw(&scene).expect("the global scope over IDLE draws on the CPU").clone();
        let mut renderer = Renderer::new(&gpu, OFFSCREEN_FORMAT);
        renderer.upload_glyphs(&gpu, raster.into_atlas());
        let target = Offscreen::new(&gpu, px.0, px.1);
        renderer.draw(&gpu, &target.view, &scene, false);
        wait_idle(&gpu);
        let rgba = target.read_premultiplied(&gpu).expect("readback");
        let mut worst = 0u8;
        let mut over = 0usize;
        for (i, &p) in cpu.pixels.iter().enumerate() {
            let c = [(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8];
            let g = &rgba[i * 4..i * 4 + 4];
            let d = c.iter().zip(g).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
            worst = worst.max(d);
            over += usize::from(d > 1);
        }
        let img = Image {
            width: px.0,
            height: px.1,
            rgba: cpu
                .pixels
                .iter()
                .flat_map(|&p| [(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8])
                .collect(),
        };
        img.save(&format!("c_12_global_cpu@{scale}x"));
        eprintln!("global scope CPU vs GPU @{scale}x: worst {worst}, {over} px over 1");
        assert!(worst <= 1, "CPU and GPU differ by {worst} levels ({over} px over 1)");
    }
}

// -------------------------------------------------------------------------------------------
// Responsive sizes

#[test]
fn every_scope_fits_responsive_sizes() {
    let sizes: [((f32, f32), WindowMode); 6] = [
        ((560.0, 336.0), WindowMode::Normal),
        ((360.0, 336.0), WindowMode::Normal),
        ((426.0, 216.0), WindowMode::Arranged),
        ((1920.0, 1032.0), WindowMode::Maximized),
        ((1280.0, 720.0), WindowMode::Normal),
        ((1336.0, 720.0), WindowMode::Normal),
    ];
    for (size, mode) in sizes {
        for scope in ["session", "file", "filter", "global"] {
            let (state, codecs) = match scope {
                "session" => (million(&[(0, 500), (1, 100)], 0.82), Vec::new()),
                "file" => {
                    let s = mixed_session(24, 17, 2, 42);
                    let c = codecs_by_extension(&s);
                    (s, c)
                }
                "filter" => hundred_types(),
                _ => (FixtureState::default(), Vec::new()),
            };
            eprintln!("{scope} at {}x{} {mode:?}", size.0, size.1);
            let Some(mut r) = Run::new(state, codecs, size, 1.0) else { return };
            if mode != WindowMode::Normal {
                r.h.ui.set_window_mode(mode);
                r.step(0.3);
            }
            match scope {
                "session" => {
                    let (id, _) = r.find(|l| l.starts_with("100 Docs")).expect("docs band");
                    r.act(id, Action::Click, None);
                }
                "file" => {
                    // A tile clear of the title-bar strip, where small windows put their first row.
                    let tiles: Vec<Node> =
                        r.nodes().into_iter().filter(|(_, n)| n.role() == Role::ListItem).map(|(_, n)| n).collect();
                    let tile = tiles.iter().find(|n| r.center(n).y >= 60.0).expect("a tile below the chrome");
                    r.click(r.center(tile));
                }
                "filter" => {
                    r.key(Key::Char('k'), true);
                    // Fixed frames slide the compartment in: click where the chips come to rest.
                    r.step(0.6);
                    match r.find(|l| l == "SVG, 42 files") {
                        Some((_, svg)) => r.click(r.center(&svg)),
                        None => {
                            // Narrow rows page the chips: SVG is reached through the input.
                            r.type_text("svg");
                            r.key(Key::Enter, false);
                        }
                    }
                    r.step(0.6);
                    r.labelled("SESSION \u{b7} SVG (42)");
                }
                _ => r.h.ui.command(Command::Settings),
            }
            r.step(1.0);
            let ctx = format!("{scope} at {}x{} {mode:?}", size.0, size.1);
            assert!(r.h.ui.compartment_rect().is_some(), "{ctx}: open");
            r.assert_contained(&ctx);
            if mode == WindowMode::Normal {
                assert_eq!(r.h.ui.size().0, size.0, "{ctx}: the width stays");
            } else {
                assert_eq!(r.h.ui.size(), size, "{ctx}: fixed frames inset the compartment");
            }
            if scope == "global" && size.0 >= 1280.0 {
                let (out, _) = r.labelled("Output");
                r.act(out, Action::Click, None);
                let right = r
                    .nodes()
                    .into_iter()
                    .filter(|(_, n)| matches!(n.role(), Role::RadioGroup | Role::SpinButton))
                    .map(|(_, n)| r.rect(&n).right())
                    .fold(0.0f32, f32::max);
                assert!((size.0 * 0.80..=size.0 - 19.0).contains(&right), "{ctx}: row ends at {right}");
            }
            r.render(&format!("r_{}x{}_{scope}", size.0, size.1));
        }
    }
}

// -------------------------------------------------------------------------------------------
// Cost

fn pct(v: &mut [f64], q: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * q).round() as usize]
}

/// CPU `update` + `build` per frame from the open through the 0.5 s after it; the first frame
/// lays the panel out. Release builds assert 1.0 ms with 100 tiles and the 8.3 ms frame for
/// every case.
#[test]
fn opening_the_compartment_fits_the_frame_budget() {
    struct Case {
        name: &'static str,
        state: fn() -> (FixtureState, Vec<Codec>),
        size: (f32, f32),
        scale: f32,
        maximized: bool,
        open: fn(&mut Ui),
        /// Typed one frame after the open, once the input has focus.
        typed: &'static str,
    }
    fn filter(ui: &mut Ui) {
        ui.set_modifiers(Modifiers { ctrl: true, ..Modifiers::default() });
        ui.key(Key::Char('k'), true);
        ui.set_modifiers(Modifiers::default());
    }
    let tiles = || {
        let s = mixed_session(100, 60, 4, 30);
        let c = codecs_by_extension(&s);
        (s, c)
    };
    let cases = [
        Case {
            name: "100 tiles, FILE",
            state: tiles,
            size: SIZE,
            scale: 1.0,
            maximized: false,
            open: |ui| {
                ui.pointer_moved(Point::new(200.0, 100.0));
                ui.primary_button(true);
                ui.primary_button(false);
            },
            typed: "",
        },
        Case {
            name: "100 tiles, global",
            state: tiles,
            size: SIZE,
            scale: 1.0,
            maximized: false,
            open: |ui| ui.command(Command::Settings),
            typed: "",
        },
        Case {
            name: "100 types, filter",
            state: hundred_types,
            size: SIZE,
            scale: 1.0,
            maximized: false,
            open: filter,
            typed: "svg",
        },
        Case {
            name: "1M files, filter",
            state: || (million(&[(0, 1_000_000)], 0.64), Vec::new()),
            size: SIZE,
            scale: 1.0,
            maximized: false,
            open: filter,
            typed: "IMG_0000042",
        },
        Case {
            name: "100 tiles, max, global",
            state: tiles,
            size: (2560.0, 1440.0),
            scale: 1.5,
            maximized: true,
            open: |ui| ui.command(Command::Settings),
            typed: "",
        },
    ];
    eprintln!("\ncompartment open, CPU update + build per frame (ms):");
    eprintln!("{:<24} {:>8} {:>8} {:>8} {:>8}", "", "first", "p50", "p99", "max");
    for c in cases {
        let (state, codecs) = (c.state)();
        let backend = Configured::new(state, codecs);
        let mut ui = Ui::new(Box::new(backend), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
        ui.set_placement(Some(Point::new(100.0, TOP)), Some(WORK));
        if c.maximized {
            ui.set_window_mode(WindowMode::Maximized);
        }
        ui.set_size(c.size, c.scale);
        let mut scene = Scene::new();
        let mut size = c.size;
        let mut now = 0.0;
        let mut frame = |ui: &mut Ui, now: f64, size: &mut (f32, f32)| {
            let started = Instant::now();
            ui.update(now);
            if let Some(r) = ui.take_frame_request() {
                ui.set_placement(Some(Point::new(r.x, r.y)), Some(WORK));
                *size = (r.w, r.h);
                ui.set_size(*size, c.scale);
            }
            let px = ((size.0 * c.scale).round() as u32, (size.1 * c.scale).round() as u32);
            ui.build(&mut scene, px);
            let _ = ui.take_glyph_uploads();
            let _ = ui.take_preview_uploads();
            started.elapsed().as_secs_f64() * 1e3
        };
        while now < 1.5 {
            now += 1.0 / 120.0;
            frame(&mut ui, now, &mut size);
        }
        // Warm the panel's glyphs once (open and close), as any second open finds them.
        (c.open)(&mut ui);
        for k in 0..60 {
            now += 1.0 / 120.0;
            frame(&mut ui, now, &mut size);
            if k == 0 && !c.typed.is_empty() {
                ui.text_input(c.typed);
            }
        }
        ui.key(Key::Escape, true);
        ui.key(Key::Escape, true);
        ui.key(Key::Escape, true);
        for _ in 0..90 {
            now += 1.0 / 120.0;
            frame(&mut ui, now, &mut size);
        }
        assert!(ui.compartment_rect().is_none(), "{}: closed again", c.name);
        (c.open)(&mut ui);
        let mut times = Vec::with_capacity(60);
        for k in 0..60 {
            now += 1.0 / 120.0;
            times.push(frame(&mut ui, now, &mut size));
            if k == 0 && !c.typed.is_empty() {
                ui.text_input(c.typed);
            }
        }
        if !c.typed.is_empty() {
            let field = ui.text_field();
            assert!(field.is_some(), "{}: the filter input has focus", c.name);
        }
        assert!(ui.compartment_rect().is_some(), "{}: open", c.name);
        let first = times[0];
        let max = times.iter().copied().fold(0.0, f64::max);
        let (p50, p99) = (pct(&mut times, 0.5), pct(&mut times, 0.99));
        eprintln!("{:<24} {first:>8.3} {p50:>8.3} {p99:>8.3} {max:>8.3}", c.name);
        if !cfg!(debug_assertions) {
            assert!(p99 <= 1000.0 / 120.0, "{}: p99 {p99:.3} ms over a 120 Hz frame", c.name);
            if c.name.starts_with("100 tiles") && !c.maximized {
                assert!(max <= 1.0, "{}: {max:.3} ms over the 1.0 ms tiles budget", c.name);
            }
        }
    }
}
