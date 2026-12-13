//! Test-only fixtures: a scripted backend with synthetic files, and a headless harness that
//! drives `Ui` with synthetic time and renders it offscreen.

#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use lighter_plugin_sdk::ParamValue;
use lighter_ui::backend::{
    Backend, BackendError, BackendEvent, BackendStatus, CancelTarget, FileIndex, FileInfo, GroupSummary, Origin,
    Preview, Scope, Submission, SurfaceData, SurfaceKind, Totals, Waker,
};
use lighter_ui::cells::{Cell, CellMirror, CellState, CellUpdate, DECAY_MAX};
use lighter_ui::raster::Raster;
use lighter_ui::render::{FrameStats, GpuContext, OFFSCREEN_FORMAT, Offscreen, Renderer, surface_extent, wait_idle};
use lighter_ui::scene::{Scene, WindowShape};
use lighter_ui::text::TextSystem;
use lighter_ui::theme::geometry;
use lighter_ui::ui::{Ui, UiOptions};

/// Synthetic session state shared between the test and the backend it drives.
#[derive(Default)]
pub struct FixtureState {
    pub files: Vec<FileInfo>,
    pub cells: Vec<u32>,
    pub previews: Vec<Option<Preview>>,
    pub waveforms: Vec<Option<Arc<[u8]>>>,
    pub events: VecDeque<BackendEvent>,
    pub updates: Vec<CellUpdate>,
    pub resync: bool,
    pub submitted: Vec<PathBuf>,
    pub run: Option<lighter_ui::backend::RunState>,
    pub commands: Vec<(lighter_ui::backend::RunAction, Option<FileIndex>)>,
    /// `surface()` calls answered with data: the UI's preview and waveform fetches.
    pub surface_reads: usize,
    /// Per-group totals kept incrementally (a real engine answers `groups()` in O(groups)).
    stats: Vec<GroupSummary>,
    stats_len: usize,
}

impl FixtureState {
    /// Sets a cell and queues the update the way the engine's ring would.
    pub fn set_cell(&mut self, index: usize, cell: Cell) {
        self.account(index, -1);
        self.cells[index] = cell.0;
        self.account(index, 1);
        self.updates.push(CellUpdate { index: index as u32, packed: cell.0 });
    }

    pub fn finish(&mut self, index: usize, percent: u8) {
        self.account(index, -1);
        let f = &mut self.files[index];
        f.bytes_out = Some(f.bytes_in * u64::from(100 - percent) / 100);
        let c = Cell(self.cells[index]);
        self.cells[index] = Cell::pack(c.group(), CellState::Done, false, percent, c.luma_hash(), DECAY_MAX).0;
        self.account(index, 1);
        self.updates.push(CellUpdate { index: index as u32, packed: self.cells[index] });
        self.events.push_back(BackendEvent::FileUpdated(index as FileIndex));
    }

    /// (group, bytes in, bytes out, finished) of file `i`.
    fn contribution(&self, i: usize) -> (u8, u64, u64, u64) {
        let c = Cell(self.cells[i]);
        let finished = u64::from(matches!(c.state(), CellState::Done | CellState::Settled));
        match self.files.get(i) {
            Some(f) => (c.group(), f.bytes_in, f.bytes_out.unwrap_or(f.bytes_in), finished),
            None => {
                let out = if c.state() == CellState::Done {
                    412_600 * u64::from(100 - c.value().min(100)) / 100
                } else {
                    412_600
                };
                (c.group(), 412_600, out, finished)
            }
        }
    }

    fn account(&mut self, i: usize, sign: i64) {
        if self.stats_len != self.cells.len() {
            return;
        }
        let (group, bytes_in, bytes_out, finished) = self.contribution(i);
        let pos = match self.stats.iter().position(|g| g.group == group) {
            Some(p) => p,
            None => {
                self.stats.push(GroupSummary {
                    group,
                    name: ["images", "docs", "video", "audio", "misc"]
                        .get(group as usize)
                        .unwrap_or(&"other")
                        .to_string(),
                    files: 0,
                    bytes_in: 0,
                    bytes_out: 0,
                    finished: 0,
                });
                self.stats.sort_by_key(|g| g.group);
                self.stats.iter().position(|g| g.group == group).expect("just inserted")
            }
        };
        let g = &mut self.stats[pos];
        let add = |v: &mut u64, d: u64| *v = v.wrapping_add_signed(sign * d as i64);
        add(&mut g.files, 1);
        add(&mut g.bytes_in, bytes_in);
        add(&mut g.bytes_out, bytes_out);
        add(&mut g.finished, finished);
    }

    fn groups(&mut self) -> Vec<GroupSummary> {
        if self.stats_len != self.cells.len() {
            self.stats.clear();
            self.stats_len = self.cells.len();
            for i in 0..self.cells.len() {
                self.account(i, 1);
            }
        }
        self.stats.iter().filter(|g| g.files > 0).cloned().collect()
    }
}

#[derive(Clone)]
pub struct FixtureBackend {
    pub state: Rc<RefCell<FixtureState>>,
}

impl FixtureBackend {
    pub fn new(state: FixtureState) -> FixtureBackend {
        let n = state.files.len().max(state.cells.len()) as u32;
        let mut state = state;
        state.resync = true;
        if n > 0 {
            state.events.push_front(BackendEvent::FilesAdded { first: 0, count: n });
            state.events.push_back(BackendEvent::GroupsChanged);
            for i in 0..state.previews.len().min(100) {
                if state.previews[i].is_some() || state.waveforms.get(i).is_some_and(Option::is_some) {
                    state.events.push_back(BackendEvent::SurfaceReady(i as FileIndex));
                }
            }
        }
        FixtureBackend { state: Rc::new(RefCell::new(state)) }
    }
}

impl Backend for FixtureBackend {
    fn connect(&mut self, _waker: Waker) {}

    fn status(&self) -> BackendStatus {
        BackendStatus::Connected
    }

    fn submit(&mut self, submission: Submission) -> Result<(), BackendError> {
        if let Submission::Paths { paths, .. } = submission {
            self.state.borrow_mut().submitted.extend(paths);
        }
        Ok(())
    }

    fn poll(&mut self, events: &mut Vec<BackendEvent>) {
        events.extend(self.state.borrow_mut().events.drain(..));
    }

    fn drain_cells(&mut self, mirror: &mut CellMirror) {
        let mut s = self.state.borrow_mut();
        if std::mem::take(&mut s.resync) {
            mirror.replace(&s.cells);
            s.updates.clear();
        } else {
            let updates = std::mem::take(&mut s.updates);
            mirror.apply_all(&updates);
        }
    }

    fn file(&self, index: FileIndex) -> Option<FileInfo> {
        let s = self.state.borrow();
        if let Some(f) = s.files.get(index as usize) {
            return Some(f.clone());
        }
        // Large sessions: synthesise names on demand instead of storing a million strings.
        let c = Cell(*s.cells.get(index as usize)?);
        Some(FileInfo {
            name: format!("IMG_{index:07}.jpg"),
            path: None,
            group: c.group(),
            kind: SurfaceKind::Image,
            bytes_in: 412_600,
            bytes_out: (c.state() == CellState::Done).then_some(89_400),
            page_aspect: None,
            ssim: None,
            error: None,
        })
    }

    fn surface(&self, index: FileIndex) -> Option<SurfaceData> {
        let mut s = self.state.borrow_mut();
        let data = match s.previews.get(index as usize) {
            Some(Some(p)) => Some(SurfaceData::Image(p.clone())),
            _ => s.waveforms.get(index as usize).cloned().flatten().map(SurfaceData::Waveform),
        };
        s.surface_reads += usize::from(data.is_some());
        data
    }

    fn groups(&self) -> Vec<GroupSummary> {
        self.state.borrow_mut().groups()
    }

    fn totals(&self) -> Totals {
        let groups = self.groups();
        let s = self.state.borrow();
        Totals {
            files: s.cells.len() as u64,
            bytes_in: groups.iter().map(|g| g.bytes_in).sum(),
            bytes_out: groups.iter().map(|g| g.bytes_out).sum(),
            finished: groups.iter().map(|g| g.finished).sum(),
            failed: s.files.iter().filter(|file| file.error.is_some()).count() as u64,
            skipped: 0,
            discovering: false,
        }
    }

    fn value(&self, _scope: &Scope, _key: &str) -> Option<(ParamValue, Origin)> {
        None
    }

    fn set_override(&mut self, _scope: Scope, _key: &str, _value: ParamValue) -> Result<(), BackendError> {
        Ok(())
    }

    fn reset(&mut self, _scope: Scope) -> Result<(), BackendError> {
        Ok(())
    }

    fn apply(&mut self, _scope: Scope) -> Result<(), BackendError> {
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

    fn run_state(&self, _: Option<FileIndex>) -> Option<lighter_ui::backend::RunState> {
        self.state.borrow().run
    }

    fn run_action(
        &mut self,
        action: lighter_ui::backend::RunAction,
        file: Option<FileIndex>,
    ) -> Result<(), BackendError> {
        self.state.borrow_mut().commands.push((action, file));
        Ok(())
    }

    fn remove(&mut self, _files: &[FileIndex]) -> Result<(), BackendError> {
        Ok(())
    }
}

fn hash(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846C_A68B);
    x ^ (x >> 16)
}

fn noise(x: u32, y: u32, seed: u32) -> f32 {
    (hash(x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663) ^ seed) & 0xFF) as f32 / 255.0
}

/// A procedural "brutalist facade": angled concrete planes with form-tie dots. Test-only data
/// standing in for a codec preview frame.
pub fn synthetic_photo(w: u32, h: u32, seed: u32) -> Preview {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    let angle = 0.5 + (seed % 7) as f32 * 0.17;
    let (ca, sa) = (angle.cos(), angle.sin());
    let step = 60.0 + (seed % 5) as f32 * 18.0;
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32, y as f32);
            let d = fx * ca + fy * sa;
            let band = (d / step).floor();
            let t = d / step - band;
            let face = if t < 0.62 { 0.55 + 0.12 * ((band as i32 % 3) as f32) } else { 0.22 };
            let tie = ((fx % 24.0) - 12.0).abs() < 1.2 && ((fy % 24.0) - 12.0).abs() < 1.2 && t < 0.62;
            let mut l = face - if tie { 0.25 } else { 0.0 };
            l += (noise(x, y, seed) - 0.5) * 0.08;
            let v = (l.clamp(0.0, 1.0) * 255.0) as u8;
            rgba.extend_from_slice(&[v, v.saturating_sub(3), v.saturating_sub(6), 255]);
        }
    }
    Preview { width: w, height: h, rgba: Arc::from(rgba) }
}

pub fn waveform(seed: u32) -> Arc<[u8]> {
    (0..256u32)
        .map(|i| {
            let env = ((i as f32 / 256.0) * std::f32::consts::PI).sin();
            (env * (0.35 + 0.65 * noise(i, seed, 7)) * 255.0) as u8
        })
        .collect()
}

pub fn file(name: &str, group: u8, kind: SurfaceKind, bytes_in: u64) -> FileInfo {
    FileInfo {
        name: name.into(),
        path: None,
        group,
        kind,
        bytes_in,
        bytes_out: None,
        page_aspect: (kind == SurfaceKind::Document).then_some(16.0 / 9.0),
        ssim: None,
        error: None,
    }
}

pub fn cell(group: u8, state: CellState, value: u8, seed: u32) -> Cell {
    Cell::pack(group, state, false, value, (hash(seed) & 0xFF) as u8, 0)
}

/// A rendered frame, straight-alpha RGBA8.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    pub fn px(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2], self.rgba[i + 3]]
    }

    pub fn rgb(&self, x: u32, y: u32) -> [u8; 3] {
        let p = self.px(x, y);
        [p[0], p[1], p[2]]
    }

    /// Writes a PNG into `$LIGHTER_UI_SHOTS` when set (visual review); a no-op otherwise.
    pub fn save(&self, name: &str) {
        let Some(dir) = std::env::var_os("LIGHTER_UI_SHOTS") else { return };
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("create shots dir");
        let path = dir.join(format!("{name}.png"));
        let file = std::fs::File::create(&path).expect("create png");
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), self.width, self.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().expect("png header");
        w.write_image_data(&self.rgba).expect("png data");
    }
}

/// Headless UI + renderer at a fixed logical size and scale.
pub struct Harness {
    pub ui: Ui,
    pub scene: Scene,
    pub size_px: (u32, u32),
    device: Device,
    pub now: f64,
    cells_synced: bool,
}

enum Device {
    Gpu(Box<(GpuContext, Renderer, Offscreen)>),
    Cpu(Box<Raster>),
}

impl Harness {
    /// CPU mode (or a machine without a compatible GPU) runs the same visual assertions.
    pub fn new(backend: Box<dyn Backend>, size: (f32, f32), scale: f32) -> Option<Harness> {
        Harness::with_texture_limit(backend, size, scale, None)
    }

    /// As [`Harness::new`], with the swapchain limited to `limit` px per side instead of the
    /// adapter's texture limit (exercises the clamp at a size that can be read back).
    pub fn with_texture_limit(
        backend: Box<dyn Backend>,
        size: (f32, f32),
        scale: f32,
        limit: Option<u32>,
    ) -> Option<Harness> {
        let _ = tracing_subscriber::fmt().with_test_writer().with_env_filter("warn").try_init();
        let gpu = match GpuContext::new() {
            Ok(gpu) => Some(gpu),
            Err(err) if matches!(std::env::var("LIGHTER_RENDERER").as_deref(), Ok("gpu" | "gpu-software")) => {
                panic!("the requested GPU adapter is unavailable: {err}")
            }
            Err(err) => {
                eprintln!("running on CPU: {err}");
                None
            }
        };
        let max_texture = gpu.as_ref().map_or(16384, |gpu| gpu.max_texture);
        let limit = limit.map_or(max_texture, |l| l.min(max_texture));
        let options = UiOptions {
            shape: WindowShape::Shader { radius: geometry::CORNER_RADIUS },
            os_border: false,
            reduced_motion: false,
            show_backend_status: false,
        };
        let mut ui = Ui::new(backend, TextSystem::new(), options, Waker::new(|| {}), 0.0);
        ui.set_preview_atlas_limit(max_texture);
        // As the app: past the texture limit the frame renders at one uniform factor.
        let px = ((size.0 * scale).round() as u32, (size.1 * scale).round() as u32);
        let ((w, h), factor) = surface_extent(px, limit);
        ui.set_size(size, scale * factor);
        let device = if let Some(gpu) = gpu {
            let renderer = Renderer::new(&gpu, OFFSCREEN_FORMAT);
            let target = Offscreen::new(&gpu, w, h);
            Device::Gpu(Box::new((gpu, renderer, target)))
        } else {
            Device::Cpu(Box::default())
        };
        let mut harness = Harness { device, ui, scene: Scene::new(), size_px: (w, h), now: 0.0, cells_synced: false };
        harness.ui.update(0.0);
        Some(harness)
    }

    /// Advances synthetic time to `t` in 120 Hz frames (update + build, no GPU submit), as the
    /// app would while animating; uploads accumulate until the next `frame`/`render`.
    pub fn step_to(&mut self, t: f64) {
        let size_px = self.size_px;
        while self.now + 1e-9 < t {
            self.now = (self.now + 1.0 / 120.0).min(t);
            self.ui.update(self.now);
            self.ui.build(&mut self.scene, size_px);
        }
    }

    pub fn resize(&mut self, size: (u32, u32)) {
        if size == self.size_px {
            return;
        }
        self.size_px = size;
        if let Device::Gpu(device) = &mut self.device {
            device.2 = Offscreen::new(&device.0, size.0, size.1);
        }
    }

    pub fn gpu_renderer(&mut self) -> Option<&mut Renderer> {
        match &mut self.device {
            Device::Gpu(device) => Some(&mut device.1),
            Device::Cpu(_) => None,
        }
    }

    /// Builds and submits one frame without reading it back.
    pub fn frame(&mut self) -> FrameStats {
        self.ui.update(self.now);
        self.ui.build(&mut self.scene, self.size_px);
        let atlas = self.ui.preview_atlas_size();
        let (gpu, renderer, target) = match &mut self.device {
            Device::Gpu(device) => device.as_mut(),
            Device::Cpu(raster) => {
                raster.upload_glyphs(&self.ui.take_glyph_uploads());
                let size = if self.ui.has_previews() { atlas } else { 0 };
                raster.upload_previews(size, &self.ui.take_preview_uploads());
                let reduced = self.ui.options().reduced_motion;
                let (cells, perm) = self.ui.raster_data();
                raster.draw_session(&self.scene, cells, perm, reduced);
                return FrameStats {
                    prims: self.scene.prim_count(),
                    squares: raster.stats.squares as u32,
                    ..Default::default()
                };
            }
        };
        renderer.upload_glyphs(gpu, self.ui.take_glyph_uploads());
        renderer.upload_previews(gpu, atlas, self.ui.take_preview_uploads());
        if self.scene.mosaic.is_some() {
            if !self.cells_synced {
                self.ui.cells_mut().mark_all_dirty();
                self.cells_synced = true;
            }
            renderer.sync_cells(gpu, self.ui.cells_mut());
            let (generation, perm) = self.ui.permutation();
            renderer.sync_permutation(gpu, generation, perm);
        }
        let stats = renderer.draw(gpu, &target.view, &self.scene, self.ui.options().reduced_motion);
        wait_idle(gpu);
        stats
    }

    pub fn render(&mut self) -> Image {
        self.frame();
        let rgba = match &self.device {
            Device::Gpu(device) => device.2.read_rgba(&device.0).expect("readback"),
            Device::Cpu(raster) => raster
                .frame()
                .pixels
                .iter()
                .flat_map(|p| {
                    let [b, g, r, a] = p.to_le_bytes();
                    let straight = |c: u8| match a {
                        0 | 255 => c,
                        _ => ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8,
                    };
                    [straight(r), straight(g), straight(b), a]
                })
                .collect(),
        };
        Image { width: self.size_px.0, height: self.size_px.1, rgba }
    }
}

/// Builds a session of `n` files cycling through kinds, with `done`/`active` prefixes.
pub fn mixed_session(n: usize, done: usize, active: usize, progress: u8) -> FixtureState {
    let mut s = FixtureState::default();
    let kinds = [
        (SurfaceKind::Image, 0u8, "jpg"),
        (SurfaceKind::Image, 0, "png"),
        (SurfaceKind::Document, 1, "pdf"),
        (SurfaceKind::Image, 0, "webp"),
        (SurfaceKind::Image, 0, "jpg"),
        (SurfaceKind::Image, 0, "heic"),
        (SurfaceKind::Image, 0, "jpg"),
        (SurfaceKind::Document, 1, "docx"),
    ];
    for i in 0..n {
        let (kind, group, ext) = kinds[i % kinds.len()];
        let mut f = file(&format!("facade_{i:02}.{ext}"), group, kind, 4_000_000 + (i as u64 * 731_337) % 20_000_000);
        let pct = 64 + ((i * 7) % 30) as u8;
        let state = if i < done {
            f.bytes_out = Some(f.bytes_in * u64::from(100 - pct) / 100);
            CellState::Done
        } else if i < done + active {
            CellState::Active
        } else {
            CellState::Queued
        };
        let value = match state {
            CellState::Done => pct,
            CellState::Active => progress,
            _ => 0,
        };
        s.cells.push(cell(group, state, value, i as u32).0);
        s.previews.push(
            (kind == SurfaceKind::Image && state != CellState::Queued).then(|| synthetic_photo(384, 512, i as u32)),
        );
        s.waveforms.push(None);
        s.files.push(f);
    }
    s
}

/// `groups` = (group, count) bands with `done_fraction` of each finished, shaped like a real
/// engine run: files finish roughly in order, so completions thin out across a ragged frontier
/// a few percent of the band wide, with a few dozen files in flight scattered inside it.
pub fn million(groups: &[(u8, usize)], done_fraction: f32) -> FixtureState {
    let mut s = FixtureState::default();
    let total: usize = groups.iter().map(|g| g.1).sum();
    s.cells.reserve(total);
    for &(g, n) in groups {
        let frontier = n as f32 * done_fraction;
        let window = (n as f32 * 0.03).max(8.0);
        let workers = (n / 2_000).clamp(4, 48) as u32;
        for i in 0..n {
            let seed = (s.cells.len() as u32).wrapping_mul(2_654_435_761);
            let r = hash(seed ^ 0x9E37_79B9);
            let u = (r & 0xFFFF) as f32 / 65_535.0;
            // Probability that file i is finished: 1 well behind the frontier, 0 well ahead.
            let p_done = ((frontier + window - i as f32) / (2.0 * window)).clamp(0.0, 1.0);
            let in_window = p_done > 0.0 && p_done < 1.0;
            let c = if u < p_done {
                cell(g, CellState::Done, 60 + (seed % 35) as u8, seed)
            } else if in_window && (r >> 16).is_multiple_of((window as u32 / workers).max(1)) {
                cell(g, CellState::Active, (r >> 8) as u8 % 100, seed)
            } else {
                cell(g, CellState::Queued, 0, seed)
            };
            s.cells.push(c.0);
        }
    }
    s
}
