//! Panel tests against a settings store shaped like the engine's: global, session and file
//! scopes over the common parameters (docs add `DPI`), with values inherited from the global
//! tier and set explicitly per scope.

use std::cell::RefCell;
use std::collections::HashMap;

use lighter_plugin_sdk::common::{self, shell};
use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue};

use super::*;
use crate::backend::{
    BackendEvent, CancelTarget, FileInfo, Origin, RunAction, Submission, SurfaceData, SurfaceKind, Totals, Waker,
};
use crate::cells::{Cell, CellMirror, CellState};
use crate::theme::typo;

pub(crate) const DPI: ParamDef =
    ParamDef::new("dpi", "DPI", ParamKind::Number { min: 36.0, max: 600.0, step: 1.0, default: 150.0, unit: "" });
const DOCS: &[ParamDef] = &[common::INTENSITY, DPI, common::MAX_SIZE, common::METADATA];
const IMAGES: &[ParamDef] = &[
    common::INTENSITY,
    common::MAX_SIZE,
    codec_images::RESIZE,
    codec_images::RESIZE_PERCENT,
    codec_images::RESIZE_WIDTH,
    codec_images::RESIZE_HEIGHT,
    codec_images::SMALLER_ONLY,
];

/// A session of `files` files: the first `images` are PNGs (group 0), the rest PDFs (group 1).
pub(crate) struct Store {
    pub images: u32,
    pub files: u32,
    pub values: RefCell<HashMap<(String, &'static str), ParamValue>>,
    pub generation: u64,
    pub pending: u64,
    pub status: BackendStatus,
    pub notices_file: Option<std::path::PathBuf>,
    pub output: Option<std::path::PathBuf>,
    pub input: Option<std::path::PathBuf>,
    pub error: Option<String>,
    pub run: Option<crate::backend::RunState>,
    pub commands: Vec<(RunAction, Option<FileIndex>)>,
    /// The session has not been announced to the UI yet.
    fresh: bool,
}

impl Store {
    pub(crate) fn new(images: u32, docs: u32) -> Store {
        Store {
            images,
            files: images + docs,
            values: RefCell::new(HashMap::new()),
            generation: 1,
            pending: 0,
            status: BackendStatus::Connected,
            notices_file: Some("THIRD_PARTY_NOTICES.txt".into()),
            output: None,
            input: None,
            error: None,
            run: None,
            commands: Vec::new(),
            fresh: true,
        }
    }

    fn key(scope: &Scope) -> String {
        format!("{scope:?}")
    }

    fn defs(&self, scope: &Scope) -> &'static [ParamDef] {
        match scope {
            Scope::Output => {
                const OUTPUT: &[ParamDef] = &[
                    crate::engine::settings::AUTO_START,
                    crate::engine::settings::FILE_NAME,
                    crate::engine::settings::FOLDER,
                    crate::engine::settings::FILE_DATES,
                ];
                OUTPUT
            }
            Scope::Shell => shell::SHELL,
            Scope::Global { group: Some(1) } | Scope::SessionGroup(1) => DOCS,
            Scope::File(i) if *i >= self.images => DOCS,
            Scope::SessionCodec(c) if c == "pdf" => DOCS,
            Scope::SessionCodec(c) if c == "mp4" => codec_video::VIDEO_PARAMS,
            Scope::SessionCodec(c) if c == "png" => IMAGES,
            Scope::Global { group: Some(0) } => IMAGES,
            _ => common::COMMON,
        }
    }

    fn group_of(&self, i: FileIndex) -> u8 {
        u8::from(i >= self.images)
    }

    pub(crate) fn get(&self, scope: &Scope, key: &str) -> Option<ParamValue> {
        self.values.borrow().iter().find(|((s, k), _)| *s == Store::key(scope) && *k == key).map(|(_, v)| *v)
    }
}

impl Backend for Store {
    fn connect(&mut self, _waker: Waker) {}
    fn status(&self) -> BackendStatus {
        self.status
    }
    fn submit(&mut self, _submission: Submission) -> Result<(), BackendError> {
        Ok(())
    }
    fn poll(&mut self, events: &mut Vec<BackendEvent>) {
        if std::mem::take(&mut self.fresh) && self.files > 0 {
            events.push(BackendEvent::FilesAdded { first: 0, count: self.files });
            events.push(BackendEvent::GroupsChanged);
        }
    }
    fn drain_cells(&mut self, mirror: &mut CellMirror) {
        if mirror.len() != self.files as usize {
            let cells: Vec<u32> = (0..self.files)
                .map(|i| Cell::pack(self.group_of(i), CellState::Done, false, 60, (i * 37 % 251) as u8, 0).0)
                .collect();
            mirror.replace(&cells);
        }
    }
    fn file(&self, index: FileIndex) -> Option<FileInfo> {
        (index < self.files).then(|| FileInfo {
            name: self.file_names(index, 1).remove(0),
            path: self.input.clone(),
            group: self.group_of(index),
            kind: SurfaceKind::Image,
            bytes_in: 1_000_000,
            bytes_out: self.output.as_ref().map(|_| 420_000),
            page_aspect: None,
            ssim: None,
            error: self.error.clone(),
        })
    }
    fn output_path(&self, index: FileIndex) -> Option<std::path::PathBuf> {
        (index < self.files).then(|| self.output.clone()).flatten()
    }
    fn target_missed(&self, _index: FileIndex) -> bool {
        self.output.is_some()
    }
    fn surface(&self, _index: FileIndex) -> Option<SurfaceData> {
        None
    }
    fn groups(&self) -> Vec<GroupSummary> {
        let g = |group, name: &str, files| GroupSummary {
            group,
            name: name.into(),
            files,
            bytes_in: 0,
            bytes_out: 0,
            finished: 0,
        };
        vec![g(0, "Images", u64::from(self.images)), g(1, "Docs", u64::from(self.files - self.images))]
    }
    fn totals(&self) -> Totals {
        Totals { files: u64::from(self.files), ..Totals::default() }
    }
    fn value(&self, scope: &Scope, key: &str) -> Option<(ParamValue, Origin)> {
        self.get(scope, key).map(|v| (v, Origin::Session))
    }
    fn set_override(&mut self, scope: Scope, key: &str, value: ParamValue) -> Result<(), BackendError> {
        let def = self.defs(&scope).iter().find(|d| d.key == key).ok_or(BackendError::Rejected(key.into()))?;
        let value = def.validate(value).map_err(|e| BackendError::Rejected(e.to_string()))?;
        self.values.borrow_mut().insert((Store::key(&scope), def.key), value);
        self.generation += 1;
        Ok(())
    }
    fn set_text(&mut self, scope: Scope, key: &str, text: &str) -> Result<ParamValue, BackendError> {
        let def = *self.defs(&scope).iter().find(|d| d.key == key).ok_or(BackendError::Rejected(key.into()))?;
        let value = def.parse(text).map_err(|e| BackendError::Rejected(e.to_string()))?;
        self.set_override(scope, key, value)?;
        Ok(value)
    }
    fn reset(&mut self, scope: Scope) -> Result<(), BackendError> {
        let key = Store::key(&scope);
        self.values.borrow_mut().retain(|(s, _), _| *s != key);
        self.generation += 1;
        Ok(())
    }
    fn run_state(&self, _: Option<FileIndex>) -> Option<crate::backend::RunState> {
        self.run
    }
    fn run_action(&mut self, action: RunAction, file: Option<FileIndex>) -> Result<(), BackendError> {
        self.commands.push((action, file));
        Ok(())
    }
    fn apply(&mut self, _scope: Scope) -> Result<(), BackendError> {
        self.pending = 0;
        self.generation += 1;
        Ok(())
    }
    fn discard(&mut self, _scope: Scope) -> Result<(), BackendError> {
        self.pending = 0;
        self.generation += 1;
        Ok(())
    }
    fn undo(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NothingToUndo)
    }
    fn redo(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NothingToRedo)
    }
    fn cancel(&mut self, _target: CancelTarget) -> Result<(), BackendError> {
        Ok(())
    }
    fn remove(&mut self, _files: &[FileIndex]) -> Result<(), BackendError> {
        Ok(())
    }
    fn settings_generation(&self) -> u64 {
        self.generation
    }
    fn global_tabs(&self) -> Vec<GlobalTab> {
        let tab = |label: &str, scope| GlobalTab { label: label.into(), scope };
        vec![
            tab("Images", Some(Scope::Global { group: Some(0) })),
            tab("Docs", Some(Scope::Global { group: Some(1) })),
            tab("Output", Some(Scope::Output)),
            tab("Shell", Some(Scope::Shell)),
            tab("About", None),
        ]
    }
    fn settings(&self, scope: &Scope) -> Vec<Setting> {
        self.defs(scope)
            .iter()
            .map(|def| {
                let own = self.get(scope, def.key);
                let global = self.get(&Scope::Global { group: None }, def.key);
                let (value, origin) = match (own, global) {
                    (Some(v), _) if scope.is_global() => (v, Origin::Global),
                    (Some(v), _) if matches!(scope, Scope::File(_)) => (v, Origin::File),
                    (Some(v), _) => (v, Origin::Session),
                    (None, Some(v)) => (v, Origin::Global),
                    (None, None) => (def.default_value(), Origin::Default),
                };
                Setting { def: *def, value, origin, explicit: own.is_some(), mixed: false, display_override: None }
            })
            .collect()
    }
    fn has_overrides(&self, scope: &Scope) -> bool {
        let key = Store::key(scope);
        self.values.borrow().keys().any(|(s, _)| *s == key)
    }
    fn pending_apply(&self, scope: &Scope) -> u64 {
        if scope.is_global() { 0 } else { self.pending }
    }
    fn codecs(&self) -> Vec<CodecSummary> {
        let c = |id: &str, name: &str, group, files| CodecSummary {
            id: id.into(),
            name: name.into(),
            group,
            files,
            bytes: files * 1_000_000,
        };
        vec![c("png", "PNG", 0, u64::from(self.images)), c("pdf", "PDF", 1, u64::from(self.files - self.images))]
    }
    fn file_names(&self, first: FileIndex, count: u32) -> Vec<String> {
        (first..(first + count).min(self.files))
            .map(|i| if i < self.images { format!("facade_{i:03}.png") } else { format!("report_{i:03}.pdf") })
            .collect()
    }
    fn codec_members(&self, codec: &str, first: FileIndex, count: u32) -> Vec<FileIndex> {
        let end = (first + count).min(self.files);
        match codec {
            "png" => (first..end.min(self.images)).collect(),
            "pdf" => (first.max(self.images)..end).collect(),
            _ => Vec::new(),
        }
    }
    fn about(&self) -> About {
        About {
            version: "1.0.0".into(),
            target: "x86_64-pc-windows-msvc".into(),
            os: "Windows 11 26300".into(),
            license: "MIT or Apache-2.0".into(),
            notices: self.notices_file.clone(),
            settings_file: Some("config.toml".into()),
            releases: "https://github.com/lighter/lighter/releases".into(),
        }
    }
}

pub(crate) fn sync(
    panel: &mut Panel,
    store: &Store,
    text: &mut TextSystem,
    width: f32,
    now: f64,
) -> Option<(f32, f32)> {
    sync_at(panel, store, text, width, now, None)
}

fn sync_at(
    panel: &mut Panel,
    store: &Store,
    text: &mut TextSystem,
    width: f32,
    now: f64,
    visible_h: Option<f32>,
) -> Option<(f32, f32)> {
    let groups = store.groups();
    panel.sync(Sync {
        backend: store,
        text,
        width,
        t: 1.0,
        touch: false,
        now,
        files: u64::from(store.files),
        groups: &groups,
        visible_h,
    })
}

fn texts(panel: &Panel) -> Vec<(String, f32, f32)> {
    panel.layout.texts.iter().map(|t| (t.text.clone(), t.x, t.baseline)).collect()
}

fn find<'a>(panel: &'a Panel, text: &str) -> &'a layout::Text {
    panel.layout.texts.iter().find(|t| t.text == text).unwrap_or_else(|| panic!("{text:?} in {:?}", texts(panel)))
}

#[test]
fn result_controls_refresh_after_completion_and_fit_narrow_windows() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::File(0), 0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    assert!(panel.result().is_none());
    store.output = Some("out/facade_000 (2).webp".into());
    panel.file_updated(0);
    sync(&mut panel, &store, &mut text, 920.0, 0.1);
    let result = panel.result().unwrap();
    assert_eq!(result.name, "facade_000 (2).webp");
    assert!(result.size.contains("Over target"));
    let file = panel.header.file.as_ref().unwrap();
    find(&panel, &file.name);
    find(&panel, &crate::measured::format_size(420_000));
    find(&panel, "58% smaller");
    find(&panel, "Over target");
    assert!(panel.layout.texts.iter().any(|item| item.role == layout::Role::FileIcon(SurfaceKind::Image)));
    assert!(panel.target_rect(Target::Result(ResultAction::CopyPath)).is_none());
    for (width, t, touch) in [(920., 1., false), (360., 1.5, true), (360., 3., true)] {
        panel.sync(Sync {
            backend: &store,
            text: &mut text,
            width,
            t,
            touch,
            now: 0.2,
            files: 1,
            groups: &store.groups(),
            visible_h: None,
        });
        for action in ResultAction::RESULT {
            if action == ResultAction::CopyPath {
                let anchor = panel.target_rect(Target::ResultMore).unwrap();
                panel.press(anchor.center(), PointerKind::Mouse, &mut store);
                panel.release(anchor.center(), &mut store, 0.25);
                let height = panel.layout.height;
                panel.sync(Sync {
                    backend: &store,
                    text: &mut text,
                    width,
                    t,
                    touch,
                    now: 0.26,
                    files: 1,
                    groups: &store.groups(),
                    visible_h: None,
                });
                assert_eq!(panel.layout.height, height);
                assert!(panel.layout.menu.is_some());
            }
            let rect = panel.target_rect(Target::Result(action)).unwrap();
            assert!(rect.x >= 0. && rect.x + rect.w <= width, "{rect:?}");
            panel.press(rect.center(), PointerKind::Mouse, &mut store);
            panel.release(rect.center(), &mut store, 0.3);
            assert_eq!(panel.take_events(), vec![PanelEvent::Result(0, action)]);
        }
    }
    store.output = None;
    panel.file_updated(0);
    sync(&mut panel, &store, &mut text, 920., 0.4);
    assert!(panel.target_rect(Target::Result(ResultAction::Open)).is_none());
}

#[test]
fn original_and_result_actions_route_to_distinct_paths() {
    use crate::ui::{Ui, UiOptions};
    let input = "in/facade_000.png";
    let output = "out/facade_000 (2).webp";
    let mut store = Store::new(1, 0);
    store.input = Some(input.into());
    store.output = Some(output.into());
    let mut ui = Ui::new(Box::new(store), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.);
    ui.set_size((920., 336.), 1.);
    ui.update(0.);
    ui.open_scope(Scope::File(0));
    ui.update(0.1);
    for (action, expected) in [
        (ResultAction::OpenOriginal, UiAction::OpenFile(input.into())),
        (ResultAction::RevealOriginal, UiAction::Reveal(input.into())),
        (ResultAction::CopyOriginalPath, UiAction::CopyText(input.into())),
        (ResultAction::Open, UiAction::OpenFile(output.into())),
        (ResultAction::Reveal, UiAction::Reveal(output.into())),
        (ResultAction::CopyPath, UiAction::CopyText(output.into())),
    ] {
        ui.panel.activate(Target::Result(action), &mut *ui.backend, 0.2);
        ui.update(0.2);
        assert!(ui.take_actions().contains(&expected));
    }
}

#[test]
fn result_plus_stays_aligned_inside_its_click_area() {
    let mut store = Store::new(1, 0);
    store.input = Some("in/facade_000.png".into());
    store.output = Some("out/facade_000 (2).webp".into());
    let mut panel = Panel::new();
    let mut text = TextSystem::new();
    panel.open_scope(Scope::File(0), 0.);
    for width in [360., 400., 540., 768., 920., 1440.] {
        for t in [1., 1.25, 1.5, 2., 3.] {
            for touch in [false, true] {
                panel.sync(Sync {
                    backend: &store,
                    text: &mut text,
                    width,
                    t,
                    touch,
                    now: 0.5,
                    files: 1,
                    groups: &store.groups(),
                    visible_h: None,
                });
                let target = Target::Result(ResultAction::UseResult);
                let area = panel.target_rect(target).unwrap();
                let item = panel.layout.texts.iter().find(|item| item.target == Some(target)).unwrap();
                let min = if touch { 44. } else { 24. };
                assert!(
                    area.w >= min && area.h >= min && area.x >= 0. && area.right() <= width,
                    "{width} {t} {touch} {area:?}"
                );
                let detail = layout::Faces::new(t).file_detail;
                assert!((area.center().y - (item.baseline - detail.size * 0.36)).abs() < 0.01);
                if item.text.is_empty() {
                    assert!((area.center().x - item.x - icons::plus_size(detail.size) * 0.5).abs() < 0.01);
                } else {
                    let edge = item.x + text.measure(&item.text, &detail) + icons::result_advance(detail.size);
                    assert!((area.right() - edge - icons::RESULT_GAP).abs() < 0.01);
                }
                let open = panel.target_rect(Target::Result(ResultAction::Open)).unwrap();
                assert!(area.right() <= open.x, "{width} {t} {touch}: {area:?} {open:?}");
            }
        }
    }
}

#[test]
fn source_and_result_are_separate_until_an_overwrite_or_failure() {
    let mut store = Store::new(1, 0);
    store.input = Some("in/facade_000.png".into());
    store.output = Some("out/facade_000 (2).webp".into());
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::File(0), 0.);
    for width in [920., 360.] {
        sync(&mut panel, &store, &mut text, width, 0.);
        assert_eq!(panel.original().unwrap().name, "facade_000.png");
        assert_eq!(panel.result().unwrap().name, "facade_000 (2).webp");
        let mut frame = DrawFrame {
            area: Rect::new(0., 300., width, panel.layout.height),
            t: 1.,
            now: 0.2,
            reduced: false,
            focus: None,
            focus_visible: false,
        };
        let closed_height = panel.layout.height;
        assert!(panel.layout.texts.iter().any(|t| t.role == layout::Role::FileIcon(SurfaceKind::Image)));
        for action in ResultAction::ALL {
            let target = Target::Result(action);
            let submenu = !matches!(action, ResultAction::Open | ResultAction::Reveal | ResultAction::UseResult);
            assert!(panel.layout.menu.is_none());
            assert_eq!(panel.target_rect(target).is_none(), submenu);
            if submenu {
                let anchor = panel.target_rect(Target::ResultMore).unwrap();
                panel.press(anchor.center(), PointerKind::Mouse, &mut store);
                panel.release(anchor.center(), &mut store, 0.03);
                sync(&mut panel, &store, &mut text, width, 0.04);
                assert_eq!(panel.layout.height, closed_height);
            }
            let rect = panel.target_rect(target).unwrap();
            assert!(rect.right() <= width && rect.w >= 24. && rect.h >= 24.);
            if submenu {
                let menu = panel.layout.menu.unwrap();
                assert!(menu.contains(rect.center()) && menu.bottom() <= closed_height);
                if width >= 920. {
                    find(&panel, "facade_000 (2).webp");
                }
            }
            let run = panel.layout.texts.iter().find(|t| t.target == Some(target)).unwrap();
            let icon_only = !submenu && (width == 360. || action == ResultAction::Reveal);
            assert_eq!(run.text.is_empty(), icon_only);
            assert_eq!(panel.stop_rect(Stop::Result(action)), Some(rect));
            panel.pointer_moved(rect.center(), &mut store);
            if icon_only {
                let (hint, anchor) = panel.help_target(&frame).unwrap();
                let help =
                    if action == ResultAction::UseResult { "Edit this copy in Lighter." } else { action.label() };
                assert_eq!(hint, help);
                assert_eq!(anchor.y, rect.y + frame.area.y);
                panel.pointer_left();
                frame.focus = Some(Stop::Result(action));
                frame.focus_visible = true;
                assert_eq!(panel.help_target(&frame), Some((help, anchor)));
                frame.focus = None;
                frame.focus_visible = false;
            }
            panel.press(rect.center(), PointerKind::Mouse, &mut store);
            panel.release(rect.center(), &mut store, 0.1);
            assert_eq!(panel.take_events(), vec![PanelEvent::Result(0, action)]);
            sync(&mut panel, &store, &mut text, width, 0.11);
            assert!(panel.layout.menu.is_none());
        }
    }
    store.output = store.input.clone();
    panel.file_updated(0);
    sync(&mut panel, &store, &mut text, 920., 0.2);
    assert!(panel.original().is_none());
    assert!(panel.result().unwrap().size.contains("Undo restores original"));
    store.output = None;
    store.error = Some("Cannot decode".into());
    panel.file_updated(0);
    sync(&mut panel, &store, &mut text, 920., 0.3);
    assert!(panel.original().is_some());
    assert!(panel.result().is_none());
    assert!(panel.error_rect().is_some());
}

#[test]
fn unchanged_requires_an_original_and_errors_never_offer_result_actions() {
    let store = Store::new(1, 0);
    let mut info = store.file(0).unwrap();
    info.bytes_out = Some(info.bytes_in);
    assert!(FileResult::read(&store, 0, &info).is_none());
    info.path = Some("original.png".into());
    assert!(FileResult::read(&store, 0, &info).unwrap().original);
    info.error = Some("failed".into());
    assert!(FileResult::read(&store, 0, &info).is_none());
}

#[test]
fn session_group_is_one_row_flush_right_like_render_09() {
    let store = Store::new(500, 100);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::SessionGroup(1), 0.0);
    let (h, h_min) = sync(&mut panel, &store, &mut text, 920.0, 0.0).expect("open");
    assert_eq!((h, h_min), (84.0, 84.0), "one 84 row: header and parameters share it");
    // The label face draws it upper case; the text keeps the group's name for assistive tools.
    let header = find(&panel, "SESSION \u{b7} Docs (100)");
    assert_eq!((header.x, header.baseline), (20.0, 34.0));
    let reset = find(&panel, "Reset");
    assert_eq!(reset.ink, layout::Ink::Button { enabled: false }, "nothing overridden yet");
    for label in ["INTENSITY", "DPI", "MAX SIZE", "METADATA"] {
        assert_eq!(find(&panel, label).baseline, 34.0, "{label} on the header's baseline");
    }
    assert_eq!(find(&panel, "150").baseline, 58.0);
    // The first enum (≤ 4 options) is a strip, its selection bracketed; the rest cycle.
    let balanced = find(&panel, "Balanced");
    assert!(balanced.bracket && balanced.ink == layout::Ink::Muted, "inherited values are muted");
    assert!(find(&panel, "Lossless").target == Some(Target::Option(0, 0)));
    assert_eq!(find(&panel, "Strip").target, Some(Target::Value(3)), "METADATA cycles");
    // Columns 45 apart, flush right in the 880 measure.
    let metadata = find(&panel, "METADATA");
    let right = metadata.x + text.measure("METADATA", &typo::LABEL);
    assert!(right <= 900.5 && right > 850.0, "right edge {right}");
    assert!(find(&panel, "INTENSITY").x > reset.x + 100.0, "parameters sit right of the header");
}

#[test]
fn overrides_show_primary_with_a_marker_and_enable_reset() {
    let mut store = Store::new(500, 100);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::SessionGroup(1), 0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    // Click "Aggressive" in the strip.
    let r = panel.target_rect(Target::Option(0, 2)).expect("aggressive");
    panel.press(r.center(), PointerKind::Mouse, &mut store);
    panel.release(r.center(), &mut store, 0.1);
    assert_eq!(store.get(&Scope::SessionGroup(1), "intensity"), Some(ParamValue::Enum(2)));
    sync(&mut panel, &store, &mut text, 920.0, 0.2);
    let aggressive = find(&panel, "Aggressive");
    assert!(aggressive.bracket && aggressive.ink == layout::Ink::Primary);
    assert!(panel.layout.texts.iter().any(|t| t.text == "\u{2022}"), "explicit values carry \u{2022}");
    assert_eq!(find(&panel, "Reset").ink, layout::Ink::Button { enabled: true });
    // Reset clears the scope.
    panel.activate(Target::Reset, &mut store, 0.3);
    assert!(!store.has_overrides(&Scope::SessionGroup(1)));
    sync(&mut panel, &store, &mut text, 920.0, 0.4);
    assert!(find(&panel, "Balanced").bracket);
}

#[test]
fn apply_ends_the_row_while_files_wait() {
    let mut store = Store::new(5_000, 100);
    store.pending = 4_210;
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::SessionGroup(0), 0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    let apply = find(&panel, "Apply all \u{b7} 4,210 files");
    assert_eq!(apply.target, Some(Target::Apply));
    let right = apply.x + text.measure(&apply.text.clone(), layout::Faces::new(1.0).style(apply.face));
    assert!(right <= 900.5, "Apply ends the row inside the measure ({right})");
    let last = panel.layout.texts.iter().map(|t| t.x).fold(0.0f32, f32::max);
    assert_eq!(apply.x, last, "nothing sits right of Apply");
    assert!(panel.stops().contains(&Stop::Apply));
    let focused = DrawFrame {
        area: Rect::new(0.0, 480.0, 920.0, 120.0),
        t: 1.0,
        now: 1.0,
        reduced: false,
        focus: Some(Stop::Apply),
        focus_visible: true,
    };
    assert!(panel.help_target(&focused).unwrap().0.contains("4,210 files"));
    panel.activate(Target::Apply, &mut store, 0.1);
    assert_eq!(store.pending, 0, "the waiting files run");
    sync(&mut panel, &store, &mut text, 920.0, 0.2);
    assert!(panel.layout.texts.iter().all(|t| !t.text.starts_with("Apply")), "no changes left to apply");
    assert!(!panel.stops().contains(&Stop::Apply));
}

#[test]
fn discard_works_on_a_narrow_panel_and_invalid_edits_cannot_apply() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    store.pending = 1;
    panel.open_scope(Scope::File(0), 0.0);
    sync(&mut panel, &store, &mut text, 320.0, 0.0);
    let apply = panel.target_rect(Target::Apply).unwrap();
    let discard = panel.target_rect(Target::Discard).unwrap();
    assert!(discard.x >= 20.0 && discard.right() < apply.x && apply.right() <= 300.5);
    assert!(panel.stops().contains(&Stop::Discard));
    panel.key(Key::Enter, Modifiers::default(), Some(Stop::Discard), &mut store, 0.1);
    assert_eq!(store.pending, 0);
    sync(&mut panel, &store, &mut text, 920.0, 0.2);
    let i = panel.rows().iter().position(|r| r.def.key == "max_size").unwrap();
    panel.activate(Target::Value(i), &mut store, 0.3);
    panel.text_input("bad", Some(Stop::Param(i)));
    sync(&mut panel, &store, &mut text, 920.0, 0.4);
    let apply = panel.target_rect(Target::Apply).unwrap().center();
    panel.press(apply, PointerKind::Mouse, &mut store);
    panel.release(apply, &mut store, 0.5);
    assert!(panel.edit.is_some());
    assert_eq!(store.get(&Scope::File(0), "max_size"), None);
    let discard = panel.target_rect(Target::Discard).unwrap().center();
    panel.press(discard, PointerKind::Mouse, &mut store);
    panel.release(discard, &mut store, 0.6);
    assert!(panel.edit.is_none());
    sync(&mut panel, &store, &mut text, 920.0, 0.7);
    assert_eq!(panel.pending(), None);
}

#[test]
fn resize_controls_follow_the_mode_and_parameter_help_tracks_hover_and_focus() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    let scope = Scope::SessionCodec("png".to_owned());
    panel.open_scope(scope.clone(), 0.0);
    let keys = |panel: &Panel| {
        panel
            .rows()
            .iter()
            .enumerate()
            .filter(|(i, _)| panel.available(*i))
            .map(|(_, row)| row.def.key)
            .collect::<Vec<_>>()
    };
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    assert_eq!(keys(&panel), ["intensity", "max_size", "resize"]);
    let mut frame = DrawFrame {
        area: Rect::new(0.0, 480.0, 920.0, 120.0),
        t: 1.0,
        now: 1.0,
        reduced: false,
        focus: None,
        focus_visible: false,
    };
    let label = panel.layout.labels.iter().find(|(i, _)| *i == 1).unwrap().1;
    panel.pointer_moved(label.center(), &mut store);
    assert!(panel.help_target(&frame).unwrap().0.contains("100%"));
    panel.pointer_left();
    let width = panel.stop_rect(Stop::Param(4)).unwrap().center();
    panel.pointer_moved(width, &mut store);
    assert!(panel.help_target(&frame).unwrap().0.contains("pixels"));
    panel.pointer_left();
    assert!(panel.help_target(&frame).is_none());
    frame.focus_visible = true;
    frame.focus = Some(Stop::Param(0));
    assert!(panel.help_target(&frame).unwrap().0.contains("quality"));
    store.set_override(scope.clone(), "resize", ParamValue::Enum(1)).unwrap();
    sync(&mut panel, &store, &mut text, 920.0, 0.2);
    assert_eq!(keys(&panel), ["intensity", "max_size", "resize", "resize_percent", "smaller_only"]);
    for mode in [2, 3] {
        store.set_override(scope.clone(), "resize", ParamValue::Enum(mode)).unwrap();
        sync(&mut panel, &store, &mut text, 920.0, 0.3);
        assert_eq!(keys(&panel), ["intensity", "max_size", "resize", "resize_width", "resize_height", "smaller_only"]);
    }
}

#[test]
fn resolution_shortcuts_edit_ordinary_fields_and_reject_out_of_range_pixels() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    let scope = Scope::Global { group: Some(0) };
    panel.open_global(0.);
    sync(&mut panel, &store, &mut text, 920., 0.);
    panel.activate(Target::FileTab(FileTab::Resize), &mut store, 0.1);
    sync(&mut panel, &store, &mut text, 920., 0.2);
    let focus = Some(Stop::Resolution(1));
    assert!(panel.key(Key::Enter, Modifiers::default(), focus, &mut store, 0.3));
    sync(&mut panel, &store, &mut text, 920., 0.4);
    assert_eq!(panel.resolution_selected(), Some(1));
    assert_eq!(store.get(&scope, "resize"), Some(ParamValue::Enum(2)));
    assert_eq!(store.get(&scope, "resize_width"), Some(ParamValue::Number(1280.)));
    assert_eq!(store.get(&scope, "resize_height"), Some(ParamValue::Number(720.)));

    let focus = Some(Stop::Param(4));
    panel.activate(Target::Value(4), &mut store, 0.5);
    panel.text_input("20000", focus);
    assert!(!panel.finish_edit(&mut store));
    assert_eq!(panel.edit.as_ref().unwrap().text, "20000");
    assert_eq!(store.get(&scope, "resize_width"), Some(ParamValue::Number(1280.)));
    let mods = Modifiers { ctrl: !cfg!(target_os = "macos"), logo: cfg!(target_os = "macos"), ..Modifiers::default() };
    assert!(panel.key(Key::Char('a'), mods, focus, &mut store, 0.6));
    panel.text_input("960", focus);
    assert!(panel.finish_edit(&mut store));
    sync(&mut panel, &store, &mut text, 920., 0.7);
    assert_eq!(store.get(&scope, "resize_width"), Some(ParamValue::Number(960.)));
    assert_eq!(panel.resolution_selected(), None);

    panel.activate(Target::Resolution(6), &mut store, 0.8);
    assert_eq!(store.get(&scope, "resize"), Some(ParamValue::Enum(3)));
    assert_eq!(store.get(&scope, "resize_height"), Some(ParamValue::Number(1920.)));
}

#[test]
fn resize_modes_never_move_settings_or_enable_irrelevant_inputs() {
    let mut text = TextSystem::new();
    for width in [360., 960., 1336.] {
        for global in [false, true] {
            let mut store = Store::new(1, 0);
            let mut panel = Panel::new();
            let scope = if global {
                panel.open_global(0.0);
                sync(&mut panel, &store, &mut text, width, 0.0);
                panel.activate(Target::FileTab(FileTab::Resize), &mut store, 0.1);
                Scope::Global { group: Some(0) }
            } else {
                let scope = Scope::SessionCodec("png".into());
                panel.open_scope(scope.clone(), 0.0);
                scope
            };
            sync(&mut panel, &store, &mut text, width, 0.2);
            let before = panel.layout.values.clone();
            let baseline = panel.layout.height;
            if global {
                assert_eq!(before.len(), 5);
                assert!(panel.stops().contains(&Stop::Reset));
            } else {
                assert_eq!(before.len(), IMAGES.len());
                assert!(before[2].2 > before[1].2, "geometry occupies a dedicated row");
                assert!(panel.layout.rules.iter().any(|(rule, _)| rule[2] > before[1].2 && rule[2] < before[2].2));
            }
            assert!(before.iter().all(|(_, r, _)| r.x >= 19.5 && r.right() <= width - 19.5));
            if width >= 960. {
                find(&panel, "Original dimensions");
                assert!(panel.is_strip(2));
            }
            assert!(!panel.stops().contains(&Stop::Param(4)));
            panel.set_value_text(4, "123", &mut store);
            panel.step_value(4, 1, &mut store);
            assert_eq!(store.get(&scope, "resize_width"), None);
            let targets = (0..4).map(|o| panel.target_rect(Target::Option(2, o))).collect::<Vec<_>>();
            for mode in [1, 2, 3, 0] {
                panel.activate(Target::Option(2, mode), &mut store, 0.3);
                store.pending = u64::from(mode != 0);
                sync(&mut panel, &store, &mut text, width, 0.4);
                assert_eq!(panel.layout.values, before, "width {width} mode {mode}");
                assert_eq!(panel.layout.height, baseline);
                for (o, hit) in targets.iter().enumerate() {
                    assert_eq!(&panel.target_rect(Target::Option(2, o)), hit);
                }
                for (i, enabled) in [(3, mode == 1), (4, mode >= 2), (5, mode >= 2), (6, mode != 0)] {
                    assert_eq!(panel.available(i), enabled);
                    assert_eq!(panel.stops().contains(&Stop::Param(i)), enabled);
                    assert_eq!(panel.target_rect(Target::Value(i)).is_some() || panel.is_strip(i), enabled);
                }
            }
        }
    }
}

#[test]
fn video_trim_warnings_remain_visible_while_typing() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::SessionCodec("mp4".into()), 0.0);
    sync(&mut panel, &store, &mut text, 1280.0, 0.0);
    let frame = DrawFrame {
        area: Rect::new(0.0, 480.0, 1280.0, 180.0),
        t: 1.0,
        now: 1.0,
        reduced: false,
        focus: None,
        focus_visible: false,
    };
    for key in ["trim_start", "trim_end"] {
        let i = panel.rows().iter().position(|r| r.def.key == key).unwrap();
        let label = panel.layout.labels.iter().find(|(p, _)| *p == i).unwrap().1;
        panel.pointer_moved(label.center(), &mut store);
        let hint = panel.help_target(&frame).unwrap().0.to_owned();
        assert!(hint.contains("re-encodes") && hint.contains("subtitles"));
        panel.pointer_left();
        panel.activate(Target::Value(i), &mut store, 0.1);
        panel.text_input("3", Some(Stop::Param(i)));
        assert_eq!(panel.help_target(&frame).unwrap().0, hint);
        panel.escape(0.2);
    }
}

#[test]
fn file_tab_bar_shows_only_category_tabs_across_run_states() {
    use crate::backend::RunState;
    let mut store = Store::new(2, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::File(1), 0.);
    for (width, t, touch) in [(920., 1., false), (360., 1., false), (360., 2., true)] {
        for state in [RunState::Queued, RunState::Running, RunState::Paused, RunState::Stopped, RunState::Finished] {
            store.run = Some(state);
            panel.sync(Sync {
                backend: &store,
                text: &mut text,
                width,
                t,
                touch,
                now: 1.,
                files: 2,
                groups: &store.groups(),
                visible_h: None,
            });
            assert!(panel.target_rect(Target::FileTab(crate::ui::panel::FileTab::Compress)).is_some());
        }
    }
}

#[test]
fn inherit_and_reset_explain_disabled_and_custom_settings() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    for scope in [Scope::File(0), Scope::SessionAll, Scope::SessionGroup(0)] {
        let mut panel = Panel::new();
        panel.open_scope(scope.clone(), 0.0);
        for enabled in [false, true] {
            if enabled {
                store.set_override(scope.clone(), "intensity", ParamValue::Enum(2)).unwrap();
            }
            for width in [360., 920.] {
                sync(&mut panel, &store, &mut text, width, 0.1);
                let mut frame = DrawFrame {
                    area: Rect::new(0., 300., width, panel.layout.height),
                    t: 1.,
                    now: 0.2,
                    reduced: false,
                    focus: None,
                    focus_visible: false,
                };
                let rect = panel.stop_rect(Stop::Reset).unwrap();
                assert_eq!(panel.target_at(rect.center()), enabled.then_some(Target::Reset));
                panel.pointer_moved(rect.center(), &mut store);
                let (message, anchor) = panel.help_target(&frame).expect("hover help");
                let message = message.to_owned();
                assert_eq!(message.contains("already"), !enabled);
                assert_eq!(anchor.y, rect.y + frame.area.y);
                if matches!(scope, Scope::File(_)) {
                    assert!(message.contains("batch settings"));
                }
                panel.pointer_left();
                assert!(panel.help_target(&frame).is_none());
                frame.focus = Some(Stop::Reset);
                frame.focus_visible = true;
                assert_eq!(panel.help_target(&frame), Some((message.as_str(), anchor)));
            }
        }
    }
}

#[test]
fn selected_file_categories_output_cycle_and_paging_preserve_the_draft() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    let scope = Scope::File(0);
    panel.open_scope(scope.clone(), 0.);
    sync(&mut panel, &store, &mut text, 920., 0.);
    let index = |key: &str| panel.rows().iter().position(|r| r.def.key == key).unwrap();
    let size = index("max_size");
    let output = index("output");
    let metadata = index("metadata");
    assert_eq!(panel.file_tab(), FileTab::Compress);
    assert!(panel.stop_rect(Stop::Param(metadata)).is_none());
    let output_bounds = panel.stop_rect(Stop::Param(output)).unwrap();
    panel.set_value_text(size, "48%", &mut store);
    panel.activate(Target::FileTab(FileTab::Advanced), &mut store, 0.1);
    sync(&mut panel, &store, &mut text, 920., 0.2);
    assert!(panel.stop_rect(Stop::Param(size)).is_none());
    assert!(panel.stop_rect(Stop::Param(metadata)).is_some());
    assert_eq!(panel.stop_rect(Stop::Param(output)), Some(output_bounds));
    assert_eq!(store.get(&scope, "max_size"), Some(ParamValue::Number(48.)));
    let choice = panel.target_rect(Target::Value(output)).unwrap().center();
    assert!(panel.setting_help(output).contains("switch to Overwrite"));
    panel.press(choice, PointerKind::Mouse, &mut store);
    panel.release(choice, &mut store, 0.25);
    sync(&mut panel, &store, &mut text, 920., 0.3);
    assert!(panel.layout.menu.is_none());
    assert_eq!(store.get(&scope, "output"), Some(ParamValue::Enum(1)));
    assert!(panel.setting_help(output).contains("replace the original"));
    assert_eq!(panel.stop_rect(Stop::Param(output)), Some(output_bounds));
    assert!(panel.key(Key::Enter, Modifiers::default(), Some(Stop::Param(output)), &mut store, 0.5));
    sync(&mut panel, &store, &mut text, 920., 0.6);
    assert_eq!(store.get(&scope, "output"), Some(ParamValue::Enum(0)));
    let choice = panel.layout.labels.iter().find(|(i, _)| *i == output).unwrap().1.center();
    panel.press(choice, PointerKind::Mouse, &mut store);
    panel.release(choice, &mut store, 0.7);
    assert_eq!(store.get(&scope, "output"), Some(ParamValue::Enum(1)));
    assert!(store.commands.is_empty());
    sync_at(&mut panel, &store, &mut text, 426., 0.8, Some(184.));
    assert!(panel.layout.menu.is_none());
    assert!(panel.stops().contains(&Stop::More));
    let mut footer = false;
    for _ in 0..panel.layout.file_pages {
        assert!(panel.layout.stops.iter().all(|(_, r)| r.y >= -0.5 && r.bottom() <= 184.5));
        footer |= panel.stop_rect(Stop::Param(output)).is_some();
        panel.activate(Target::More, &mut store, 1.);
        sync_at(&mut panel, &store, &mut text, 426., 1., Some(184.));
    }
    assert!(footer, "the output control must be accessible even in a short fixed frame");
}

#[test]
fn trim_timecodes_handle_minutes_hours_and_fractional_seconds() {
    assert_eq!(file::clock(125_000, true), "02:05.0");
    assert_eq!(file::clock(50, true), "00:00.05");
    assert_eq!(file::clock(1_230, false), "00:01.23");
    assert_eq!(file::clock(3_600_200, true), "1:00:00.2");
    assert_eq!(file::clock(110_000, false), "01:50");
    assert_eq!(file::parse_time("trim_start", "02:05.0".into()), "125");
    assert_eq!(file::parse_time("trim_end", "1:02:05.1".into()), "3725.1");
    assert_eq!(file::parse_time("trim_end", "02:65".into()), "02:65");
    assert_eq!(file::parse_time("max_size", "02:05.0".into()), "02:05.0");
}

#[test]
fn file_scope_has_no_strips_and_inherits() {
    let mut store = Store::new(500, 100);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::File(550), 0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    assert_eq!(panel.header_text(), "FILE \u{b7} report_550.pdf");
    assert!(panel.layout.hits.iter().all(|h| !matches!(h.0, Target::Option(..))), "FILE: everything cycles");
    find(&panel, "Inherit");
    // Click to type a size: 1 MB, then Enter.
    let max_size = panel.rows().iter().position(|r| r.def.key == "max_size").expect("max size");
    assert_eq!(find(&panel, "Off").ink, layout::Ink::Muted, "unset sizes read Off, muted");
    panel.activate(Target::Value(max_size), &mut store, 0.1);
    let field = panel.text_field(None, 300.0).expect("typing opens a numeric field");
    assert!(field.numeric);
    panel.key(Key::End, Modifiers::default(), Some(Stop::Param(max_size)), &mut store, 0.1);
    for _ in 0..5 {
        panel.key(Key::Backspace, Modifiers::default(), Some(Stop::Param(max_size)), &mut store, 0.1);
    }
    panel.text_input("1 MB", Some(Stop::Param(max_size)));
    assert!(panel.key(Key::Enter, Modifiers::default(), Some(Stop::Param(max_size)), &mut store, 0.2));
    assert_eq!(store.get(&Scope::File(550), "max_size"), Some(ParamValue::ByteSize(Some(1_000_000))));
    sync(&mut panel, &store, &mut text, 920.0, 0.3);
    let one = find(&panel, "1 MB");
    assert_eq!(one.ink, layout::Ink::Primary);
    // A value the parameter rejects keeps the field open and reports why.
    panel.activate(Target::Value(max_size), &mut store, 0.4);
    panel.key(Key::Home, Modifiers::default(), Some(Stop::Param(max_size)), &mut store, 0.4);
    panel.text_input("x", Some(Stop::Param(max_size)));
    panel.key(Key::Enter, Modifiers::default(), Some(Stop::Param(max_size)), &mut store, 0.5);
    assert!(panel.text_field(None, 300.0).is_some(), "still typing");
    assert!(matches!(panel.take_events().as_slice(), [PanelEvent::Error(BackendError::Rejected(_))]));
    assert!(panel.escape(0.6), "Esc cancels the edit first");
    assert!(panel.text_field(None, 300.0).is_none());
}

#[test]
fn relative_max_size_survives_typing_arrows_and_scrubbing_until_cleared() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    let scope = Scope::File(0);
    panel.open_scope(scope.clone(), 0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    let i = panel.rows().iter().position(|r| r.def.key == "max_size").unwrap();
    let focus = Some(Stop::Param(i));
    panel.activate(Target::Value(i), &mut store, 0.1);
    panel.text_input("60%", focus);
    panel.key(Key::Enter, Modifiers::default(), focus, &mut store, 0.2);
    sync(&mut panel, &store, &mut text, 920.0, 0.2);
    assert_eq!(find(&panel, "60%").target, Some(Target::Value(i)));
    panel.key(Key::Up, Modifiers::default(), focus, &mut store, 0.3);
    assert_eq!(store.get(&scope, "max_size"), Some(ParamValue::Number(61.)));
    let at = panel.target_rect(Target::Value(i)).unwrap().center();
    let to = Point::new(at.x - 60.0, at.y);
    panel.press(at, PointerKind::Mouse, &mut store);
    panel.pointer_moved(to, &mut store);
    panel.release(to, &mut store, 0.4);
    assert_eq!(store.get(&scope, "max_size"), Some(ParamValue::Number(51.)));
    panel.activate(Target::Value(i), &mut store, 0.5);
    assert_eq!(panel.edit.as_ref().unwrap().text, "51%");
    for _ in 0..3 {
        panel.key(Key::Backspace, Modifiers::default(), focus, &mut store, 0.6);
    }
    panel.key(Key::Enter, Modifiers::default(), focus, &mut store, 0.7);
    assert_eq!(store.get(&scope, "max_size"), Some(ParamValue::ByteSize(None)));
}

#[test]
fn scrubbing_steps_numbers_and_slows_away_from_the_value() {
    let mut store = Store::new(10, 10);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::SessionGroup(1), 0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    let dpi = panel.rows().iter().position(|r| r.def.key == "dpi").expect("dpi");
    let r = panel.target_rect(Target::Value(dpi)).expect("dpi value");
    let at = r.center();
    panel.press(at, PointerKind::Mouse, &mut store);
    assert_eq!(panel.pointer_moved(Point::new(at.x + 3.0, at.y), &mut store), CursorShape::ColumnResize);
    assert!(!panel.scrubbing(), "within the slop it is still a click");
    panel.pointer_moved(Point::new(at.x + 64.0, at.y), &mut store);
    assert!(panel.scrubbing());
    // 64 px at 6 px a step: 10 steps.
    assert_eq!(store.get(&Scope::SessionGroup(1), "dpi"), Some(ParamValue::Number(160.0)));
    // 40 px below the value halves the rate: 60 px more → 5 steps.
    panel.pointer_moved(Point::new(at.x + 124.0, at.y + 40.0), &mut store);
    assert_eq!(store.get(&Scope::SessionGroup(1), "dpi"), Some(ParamValue::Number(165.0)));
    panel.release(Point::new(at.x + 124.0, at.y + 40.0), &mut store, 0.5);
    assert!(panel.text_field(None, 300.0).is_none(), "a scrub does not open the field");
}

#[test]
fn keyboard_steps_cycles_and_reaches_every_control() {
    let mut store = Store::new(500, 100);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::SessionGroup(1), 0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    assert_eq!(
        panel.stops(),
        vec![Stop::Reset, Stop::Param(0), Stop::Param(1), Stop::Param(2), Stop::Param(3)],
        "Tab order follows reading order"
    );
    let none = Modifiers::default();
    let shift = Modifiers { shift: true, ..none };
    assert!(panel.key(Key::Right, none, Some(Stop::Param(0)), &mut store, 0.1));
    assert_eq!(store.get(&Scope::SessionGroup(1), "intensity"), Some(ParamValue::Enum(2)));
    panel.key(Key::Up, shift, Some(Stop::Param(1)), &mut store, 0.1);
    assert_eq!(store.get(&Scope::SessionGroup(1), "dpi"), Some(ParamValue::Number(160.0)), "Shift: ×10");
    panel.key(Key::Down, none, Some(Stop::Param(2)), &mut store, 0.1);
    assert_eq!(store.get(&Scope::SessionGroup(1), "max_size"), None, "Off stays inherited");
    panel.key(Key::Up, none, Some(Stop::Param(2)), &mut store, 0.1);
    assert_eq!(store.get(&Scope::SessionGroup(1), "max_size"), Some(ParamValue::ByteSize(Some(10_000))));
    panel.key(Key::Space, none, Some(Stop::Param(3)), &mut store, 0.1);
    assert_eq!(store.get(&Scope::SessionGroup(1), "metadata"), Some(ParamValue::Enum(1)));
    assert!(!panel.key(Key::Left, Modifiers { alt: true, ..none }, Some(Stop::Param(0)), &mut store, 0.1));
}

#[test]
fn global_defaults_tabs_rule_and_strips_like_render_12() {
    let mut store = Store::new(0, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_global(0.0);
    let (h, _) = sync(&mut panel, &store, &mut text, 920.0, 0.0).expect("open");
    assert!(h > 145.0, "title + tabs, category tabs, params + footer");
    assert_eq!(find(&panel, "GLOBAL DEFAULTS").baseline, 34.0);
    let images = find(&panel, "Images");
    assert!(images.bracket && images.baseline == 34.0, "tabs beside the title, the active one bracketed");
    assert!(panel.layout.texts.iter().all(|t| t.text != "All"), "All tab is omitted from Global UI");
    assert_eq!(panel.layout.rules[0].0[2], 61.0, "hairline_1 rule at 61");
    find(&panel, "INTENSITY");
    find(&panel, "MAX SIZE");
    find(&panel, "Compress");
    find(&panel, "Reset");
    assert!(panel.layout.texts.iter().all(|t| t.text != "\u{2022}"), "Global has no markers");
    assert_eq!(find(&panel, "Balanced").ink, layout::Ink::Primary);
    // Output tab: AUTO START, FILE NAME, FOLDER, FILE DATES.
    panel.key(Key::Tab, Modifiers { ctrl: true, ..Modifiers::default() }, None, &mut store, 0.1);
    assert_eq!(panel.tabs().1, 1);
    panel.activate(Target::Tab(2), &mut store, 0.15);
    sync(&mut panel, &store, &mut text, 920.0, 0.15);
    assert_eq!(
        panel.rows().iter().map(|r| r.def.key).collect::<Vec<_>>(),
        ["auto_start", "suffix", "folder", "preserve_timestamps"]
    );
    // Shell tab: MODE and SUBMENU.
    panel.activate(Target::Tab(3), &mut store, 0.2);
    sync(&mut panel, &store, &mut text, 920.0, 0.2);
    assert_eq!(
        panel.rows().iter().map(|r| r.def.key).collect::<Vec<_>>(),
        ["mode", "submenu", "video_action", "image_action", "doc_action", "audio_action"]
    );
    find(&panel, "App");
    let off = find(&panel, "Off");
    assert_eq!(off.target, Some(Target::Option(1, 1)), "bools are On/Off strips");
    panel.activate(Target::Option(1, 0), &mut store, 0.3);
    assert_eq!(store.get(&Scope::Shell, "submenu"), Some(ParamValue::Bool(true)));
}

#[test]
fn about_copies_the_build_line_and_opens_what_exists() {
    let mut store = Store::new(0, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.set_renderer("NVIDIA GeForce RTX 4090 (Dx12)".into());
    panel.open_global(0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    panel.activate(Target::Tab(4), &mut store, 0.1);
    sync(&mut panel, &store, &mut text, 920.0, 0.1);
    for label in ["VERSION", "LICENSE", "NOTICES", "SETTINGS", "RELEASES"] {
        find(&panel, label);
    }
    find(&panel, "MIT or Apache-2.0");
    panel.activate(Target::About(AboutItem::Version), &mut store, 0.2);
    assert_eq!(
        panel.take_events(),
        vec![PanelEvent::Action(UiAction::CopyText(
            "Lighter 1.0.0 \u{b7} x86_64-pc-windows-msvc \u{b7} Windows 11 26300 \u{b7} NVIDIA GeForce RTX 4090 (Dx12)"
                .into()
        ))]
    );
    assert!(panel.copied.value(0.2 + 0.13) > 0.99, "Copied crossfades in 120 ms");
    assert_eq!(panel.next_wake(), Some(0.2 + COPIED_FOR));
    sync(&mut panel, &store, &mut text, 920.0, 1.41);
    assert!(panel.copied.value(1.41 + 0.13) < 0.01, "and back after 1.2 s");
    panel.activate(Target::About(AboutItem::Notices), &mut store, 2.0);
    panel.activate(Target::About(AboutItem::Releases), &mut store, 2.0);
    assert_eq!(
        panel.take_events(),
        vec![
            PanelEvent::Action(UiAction::OpenFile("THIRD_PARTY_NOTICES.txt".into())),
            PanelEvent::Action(UiAction::OpenUrl("https://github.com/lighter/lighter/releases".into())),
        ]
    );
    // Without a notices file the row leaves NOTICES out.
    store.notices_file = None;
    store.generation += 1;
    sync(&mut panel, &store, &mut text, 920.0, 2.1);
    assert!(panel.layout.texts.iter().all(|t| t.text != "NOTICES"));
}

#[test]
fn filter_row_is_one_84_line_with_chips_and_matches() {
    let mut store = Store::new(4210, 1800);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_filter(&store, 0.0);
    let (h, _) = sync(&mut panel, &store, &mut text, 1280.0, 0.0).expect("open");
    assert_eq!(h, 84.0, "filter scope: 45 + 39");
    let input = find(&panel, "Filter 2 types or 6,010 files\u{2026}");
    assert_eq!((input.x, input.baseline, input.ink), (20.0, 28.0, layout::Ink::Muted));
    find(&panel, "PNG 4.2k");
    find(&panel, "PDF 1.8k");
    assert_eq!(panel.layout.rules[0], ([20.0, panel.layout.rules[0].0[1], 45.0], true), "hairline_3 rule");
    let header = find(&panel, "SESSION \u{b7} ALL (6,010)");
    assert_eq!(header.baseline, 67.0, "the one-line session row: 22 below the rule");
    assert!(find(&panel, "INTENSITY:").baseline == 67.0, "LABEL: value pairs");
    assert!(!panel.layout.separators.is_empty());
    // Typing a type name lights its files; Enter selects the chip.
    panel.text_input("pdf", Some(Stop::Input));
    while panel.scanning() {
        sync(&mut panel, &store, &mut text, 1280.0, 0.1);
    }
    assert_eq!(panel.selection().codec.as_deref(), Some("pdf"));
    assert!(!panel.selection().dims, "a match lights, it does not dim");
    assert_eq!(panel.codec_files("pdf").len(), 1800);
    panel.key(Key::Enter, Modifiers::default(), Some(Stop::Input), &mut store, 0.2);
    assert_eq!(panel.scope(), Some(&Scope::SessionCodec("pdf".into())));
    assert!(panel.selection().dims);
    sync(&mut panel, &store, &mut text, 1280.0, 0.3);
    assert!(find(&panel, "PDF 1.8k").bracket, "the selected chip is bracketed");
    // Esc clears the selection before the compartment closes.
    assert!(panel.escape(0.4));
    assert_eq!(panel.scope(), Some(&Scope::SessionAll));
    assert!(!panel.escape(0.5));
    // A file name: Enter opens FILE scope under the filter.
    panel.input_key(Key::Backspace, 0.6);
    for _ in 0..3 {
        panel.input_key(Key::Backspace, 0.6);
    }
    panel.text_input("facade_042", Some(Stop::Input));
    while panel.scanning() {
        sync(&mut panel, &store, &mut text, 1280.0, 0.7);
    }
    assert_eq!(panel.filter().and_then(Filter::current_match), Some(42));
    panel.key(Key::Enter, Modifiers::default(), Some(Stop::Input), &mut store, 0.8);
    assert_eq!(panel.scope(), Some(&Scope::File(42)));
}

#[test]
fn wide_defaults_use_both_margins_and_keep_ultrawide_controls_together() {
    let mut store = Store::new(1, 0);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_global(0.0);
    sync(&mut panel, &store, &mut text, 920., 0.0);
    panel.activate(Target::Tab(2), &mut store, 0.0);
    for width in [920., 1336., 1920., 3840.] {
        sync(&mut panel, &store, &mut text, width, 0.0);
        let edges = panel.layout.rules[0].0;
        assert_eq!([edges[0], edges[1]], [20., width - 20.]);
        let first = panel.stop_rect(Stop::Param(0)).unwrap();
        let last = panel.stop_rect(Stop::Param(3)).unwrap();
        if width <= 1920. {
            assert!(first.x >= 19.5 && first.x < width * 0.4, "controls start at {} in {width}", first.x);
            assert!(last.right() > width * 0.85, "controls end at {} in {width}", last.right());
        } else {
            assert!(first.x > 900. && last.right() < width - 900.);
            assert!(last.right() - first.x < 1900.);
        }
    }
}

#[test]
fn narrow_widths_take_the_rungs_and_never_overflow() {
    let store = Store::new(500, 100);
    let mut text = TextSystem::new();
    for scope in [Scope::SessionGroup(1), Scope::File(3)] {
        let mut previous = 0.0;
        for width in [1920.0, 920.0, 700.0, 560.0, 426.0, 360.0] {
            let mut panel = Panel::new();
            panel.open_scope(scope.clone(), 0.0);
            let (h, h_min) = sync(&mut panel, &store, &mut text, width, 0.0).expect("open");
            assert!(h >= previous - 0.5, "{scope:?} at {width}: narrower never gets shorter ({h} < {previous})");
            assert!(h_min <= h);
            previous = h;
            let faces = layout::Faces::new(1.0);
            for t in &panel.layout.texts {
                let style = faces.style(t.face);
                let mut w = text.measure(&t.text, style);
                if t.bracket {
                    w += text.measure("[", style) + text.measure("]", style) - 2.0;
                }
                assert!(t.x >= 19.5 && t.x + w <= width - 19.0, "{scope:?} at {width}: {:?} at {} + {w}", t.text, t.x);
            }
        }
    }
}

#[test]
fn paging_shows_more_rows_with_plus_n() {
    let mut store = Store::new(500, 100);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_scope(Scope::SessionGroup(1), 0.0);
    let (h, h_min) = sync_at(&mut panel, &store, &mut text, 360.0, 0.0, None).expect("open");
    assert!(h > h_min, "several rows at 360 ({h} > {h_min})");
    assert!(!panel.stops().contains(&Stop::More), "everything shows when the compartment is whole");
    sync_at(&mut panel, &store, &mut text, 360.0, 0.0, Some(h_min));
    assert!(panel.stops().contains(&Stop::More), "+N pages the rest");
    let first: Vec<Stop> = panel.stops();
    panel.activate(Target::More, &mut store, 0.1);
    sync_at(&mut panel, &store, &mut text, 360.0, 0.1, Some(h_min));
    assert_ne!(panel.stops(), first, "the next rows show");
}

#[test]
fn status_texts_when_there_is_nothing_to_show() {
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    panel.open_global(0.0);
    let backend = crate::backend::NoBackend;
    panel.sync(Sync {
        backend: &backend,
        text: &mut text,
        width: 920.0,
        t: 1.0,
        touch: false,
        now: 0.0,
        files: 0,
        groups: &[],
        visible_h: None,
    });
    assert_eq!(panel.status(), Some("Engine not connected"));
    find(&panel, "Engine not connected");
}

#[test]
fn selected_stopped_or_paused_file_keeps_a_preview_without_opening_resize() {
    let mut store = Store::new(1, 0);
    store.input = Some(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../xtask/fixtures/photo.png"));
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let wake = Waker::new(move || {
        let _ = tx.send(());
    });
    panel.open_scope(Scope::File(0), 0.);
    for state in [RunState::Stopped, RunState::Paused, RunState::Ready] {
        store.run = Some(state);
        sync(&mut panel, &store, &mut text, 920., 0.);
        assert_eq!(panel.file_tab(), FileTab::Compress);
        loop {
            panel.sync_preview(&store, &wake, 0., false);
            if panel.selected_preview().is_some() {
                break;
            }
            rx.recv_timeout(std::time::Duration::from_secs(10)).expect("source preview");
        }
    }
    store.run = Some(RunState::Running);
    sync(&mut panel, &store, &mut text, 920., 1.);
    panel.sync_preview(&store, &wake, 1., false);
    assert!(panel.selected_preview().is_none(), "running files show progress");
}

#[test]
fn selection_and_pdf_image_tools_work_cleanly() {
    let mut store = Store::new(2, 1);
    let mut text = TextSystem::new();
    let mut panel = Panel::new();
    store.run = Some(crate::backend::RunState::Ready);
    panel.open_scope(Scope::File(0), 0.0);
    sync(&mut panel, &store, &mut text, 920.0, 0.0);
    assert_eq!(panel.rerun_label(), Some("Start"));
    find(&panel, "Start");

    store.run = Some(crate::backend::RunState::Finished);
    store.output = Some("out.webp".into());
    store.generation += 1;
    sync(&mut panel, &store, &mut text, 920.0, 0.1);
    assert_eq!(panel.rerun_label(), Some("Save another"));
    find(&panel, "Save another");

    store.pending = 1;
    store.generation += 1;
    sync(&mut panel, &store, &mut text, 920.0, 0.2);
    find(&panel, "Apply");

    panel.open_scope(Scope::Selection { files: vec![0, 1], group: None }, 0.3);
    sync(&mut panel, &store, &mut text, 920.0, 0.3);
    assert!(panel.stop_rect(Stop::CombinePdf).is_some());
    find(&panel, "Combine to PDF");

    store.input = Some("report_002.pdf".into());
    panel.open_scope(Scope::File(2), 0.4);
    let mut previews = crate::preview::PreviewStore::new(1024);
    panel.sync_documents(&mut store, &Waker::new(|| {}), &mut previews);
    sync(&mut panel, &store, &mut text, 920.0, 0.4);
    panel.activate(Target::FileTab(FileTab::Convert), &mut store, 0.4);
    panel.sync_documents(&mut store, &Waker::new(|| {}), &mut previews);
    sync(&mut panel, &store, &mut text, 920.0, 0.5);
    assert!(panel.stop_rect(Stop::Tool(Tool::Png)).is_some());
    assert!(panel.stop_rect(Stop::Tool(Tool::Jpeg)).is_some());
}
