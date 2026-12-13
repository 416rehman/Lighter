//! Placement memory: the machine-local `window-state` file.
//!
//! One `key=value` line per fact, at most 2 KB:
//!
//! ```text
//! zoom=1.3
//! entry=2560x1440@150;3840x2160@150|3840x2160@150@-3840,0|120,240|920,336|0
//! ```
//!
//! An `entry` is `setup|monitor|x,y|w,h|maximized`, most recent first, at most eight. `setup`
//! is every monitor's native size and scale (%), sorted; `monitor` is the one the window was on
//! (size, scale and position, so two identical monitors stay apart); `x,y` the outer top-left as
//! a logical offset from that monitor's work-area origin; `w,h` the slab (inner size minus any
//! compartment growth); `maximized` 0 or 1. The text zoom is the one global line.
//!
//! A temporary file and rename keep incomplete saves off disk at the destination.
//! Unreadable lines are skipped, falling back to first-run placement if necessary.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;

use crate::layout::Rect;
use crate::layout::compartment::{WINDOW_MIN, default_window_rect, restore_rect};

/// File name inside the machine-local state directory.
pub const FILE_NAME: &str = "window-state";
/// Entries kept (most recent first).
pub const MAX_ENTRIES: usize = 8;
/// The file never grows past this; older entries are dropped first.
pub const MAX_BYTES: usize = 2048;

/// One monitor as the placement memory names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MonitorKey {
    /// Native size (physical px on Windows and X11, points on macOS).
    pub w: u32,
    pub h: u32,
    /// Scale factor in percent (150 for 1.5).
    pub scale_pct: u32,
    /// Native position of the monitor's top-left on the desktop.
    pub x: i32,
    pub y: i32,
}

impl MonitorKey {
    pub fn new(w: u32, h: u32, scale: f64, x: i32, y: i32) -> MonitorKey {
        MonitorKey { w, h, scale_pct: (scale * 100.0).round().max(1.0) as u32, x, y }
    }

    /// Same panel and scale, wherever it sits.
    pub fn same_geometry(&self, other: &MonitorKey) -> bool {
        (self.w, self.h, self.scale_pct) == (other.w, other.h, other.scale_pct)
    }

    fn geometry(&self) -> String {
        format!("{}x{}@{}", self.w, self.h, self.scale_pct)
    }

    fn encode(&self) -> String {
        format!("{}@{},{}", self.geometry(), self.x, self.y)
    }

    fn decode(s: &str) -> Option<MonitorKey> {
        let mut parts = s.split('@');
        let (size, pct, pos) = (parts.next()?, parts.next()?, parts.next()?);
        let (w, h) = size.split_once('x')?;
        let (x, y) = pos.split_once(',')?;
        Some(MonitorKey {
            w: w.parse().ok()?,
            h: h.parse().ok()?,
            scale_pct: pct.parse().ok()?,
            x: x.parse().ok()?,
            y: y.parse().ok()?,
        })
    }
}

/// The monitor setup key: every monitor's size and scale, sorted, so plugging the same monitors
/// into other ports (or listing them in another order) is the same setup.
pub fn setup_key(monitors: &[MonitorKey]) -> String {
    let mut parts: Vec<String> = monitors.iter().map(MonitorKey::geometry).collect();
    parts.sort();
    parts.join(";")
}

/// Where the window was on one monitor of one setup.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub setup: String,
    pub monitor: MonitorKey,
    /// Outer top-left, logical, from the monitor's work-area origin.
    pub offset: (f32, f32),
    /// Slab size, logical.
    pub slab: (f32, f32),
    pub maximized: bool,
}

impl Entry {
    fn encode(&self) -> String {
        format!(
            "entry={}|{}|{},{}|{},{}|{}",
            self.setup,
            self.monitor.encode(),
            self.offset.0.round(),
            self.offset.1.round(),
            self.slab.0.round(),
            self.slab.1.round(),
            u8::from(self.maximized)
        )
    }

    fn decode(s: &str) -> Option<Entry> {
        let mut f = s.split('|');
        let setup = f.next()?.to_owned();
        let monitor = MonitorKey::decode(f.next()?)?;
        let pair = |s: &str| -> Option<(f32, f32)> {
            let (a, b) = s.split_once(',')?;
            let (a, b) = (a.parse::<f32>().ok()?, b.parse::<f32>().ok()?);
            (a.is_finite() && b.is_finite()).then_some((a, b))
        };
        let offset = pair(f.next()?)?;
        let slab = pair(f.next()?)?;
        let maximized = match f.next()? {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        if f.next().is_some() || setup.is_empty() || slab.0 <= 0.0 || slab.1 <= 0.0 {
            return None;
        }
        Some(Entry { setup, monitor, offset, slab, maximized })
    }
}

/// What the launch can restore on the monitor under the pointer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Restore {
    /// This setup's entry for this monitor: position, size and maximized.
    Exact { offset: (f32, f32), slab: (f32, f32), maximized: bool },
    /// Another setup's entry for a monitor of the same geometry: size only, centred.
    SizeOnly { slab: (f32, f32) },
    /// No saved placement for this window.
    FirstRun,
}

/// The parsed file.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowState {
    /// In-app text zoom `z`.
    pub zoom: f32,
    /// Most recent first.
    pub entries: Vec<Entry>,
}

impl Default for WindowState {
    fn default() -> Self {
        WindowState { zoom: 1.0, entries: Vec::new() }
    }
}

impl WindowState {
    /// Parses the file leniently: unknown keys and malformed lines are skipped.
    pub fn parse(text: &str) -> WindowState {
        let mut state = WindowState::default();
        for line in text.lines() {
            let line = line.trim();
            let Some((key, value)) = line.split_once('=') else { continue };
            match key.trim() {
                "zoom" => {
                    if let Ok(z) = value.trim().parse::<f32>()
                        && z.is_finite()
                    {
                        state.zoom = z.clamp(1.0, 3.0);
                    }
                }
                "entry" if state.entries.len() < MAX_ENTRIES => {
                    if let Some(e) = Entry::decode(value.trim())
                        && !state.entries.iter().any(|x| x.setup == e.setup && x.monitor == e.monitor)
                    {
                        state.entries.push(e);
                    }
                }
                _ => {}
            }
        }
        state
    }

    /// The file's text, trimmed to [`MAX_BYTES`] by dropping the oldest entries.
    pub fn to_text(&self) -> String {
        let mut entries: Vec<String> = self.entries.iter().take(MAX_ENTRIES).map(Entry::encode).collect();
        loop {
            let mut out = String::new();
            let _ = writeln!(out, "zoom={}", (self.zoom * 100.0).round() / 100.0);
            for e in &entries {
                out.push_str(e);
                out.push('\n');
            }
            if out.len() <= MAX_BYTES || entries.is_empty() {
                return out;
            }
            entries.pop();
        }
    }

    /// Records `entry` as the most recent for its (setup, monitor).
    pub fn record(&mut self, entry: Entry) {
        self.entries.retain(|e| !(e.setup == entry.setup && e.monitor == entry.monitor));
        self.entries.insert(0, entry);
        self.entries.truncate(MAX_ENTRIES);
    }

    /// What to restore on `monitor` in `setup`.
    pub fn lookup(&self, setup: &str, monitor: &MonitorKey) -> Restore {
        if let Some(e) = self.entries.iter().find(|e| e.setup == setup && e.monitor == *monitor) {
            return Restore::Exact { offset: e.offset, slab: e.slab, maximized: e.maximized };
        }
        match self.entries.iter().find(|e| e.monitor.same_geometry(monitor)) {
            Some(e) => Restore::SizeOnly { slab: e.slab },
            None => Restore::FirstRun,
        }
    }
}

/// The outer rect (logical, work-area coordinates: the work area is `(0, 0, work_w, work_h)`)
/// and maximized flag a launch applies for `restore`.
pub fn placement(restore: Restore, work: Rect) -> (Rect, bool) {
    match restore {
        Restore::Exact { offset, slab, maximized } => {
            (restore_rect(Rect::new(offset.0, offset.1, slab.0, slab.1), work), maximized)
        }
        Restore::SizeOnly { slab } => {
            let w = slab.0.min(work.w).max(WINDOW_MIN.0 as f32);
            let h = slab.1.min(work.h).max(WINDOW_MIN.1 as f32);
            let x = work.x + ((work.w - w) / 2.0).round();
            let y = work.y + (0.4 * (work.h - h)).round();
            (Rect::new(x.max(work.x), y.max(work.y), w, h), false)
        }
        Restore::FirstRun => (default_window_rect(work), false),
    }
}

/// Reads the file at `path`; a missing or unreadable file is an empty state.
pub fn load(path: &Path) -> WindowState {
    match std::fs::read_to_string(path) {
        Ok(text) => WindowState::parse(&text),
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%err, path = %path.display(), "cannot read the window state");
            }
            WindowState::default()
        }
    }
}

/// Writes `text` to `path` atomically: a sibling temp file, then a rename over the old file.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// The writer thread: saves the newest state it is handed, never on the UI thread.
pub struct Writer {
    tx: Option<mpsc::Sender<String>>,
    thread: Option<JoinHandle<()>>,
}

impl Writer {
    pub fn spawn(path: PathBuf) -> Writer {
        let (tx, rx) = mpsc::channel::<String>();
        let thread = std::thread::Builder::new()
            .name("lighter-window-state".into())
            .spawn(move || {
                while let Ok(mut text) = rx.recv() {
                    // Coalesce: only the newest snapshot matters.
                    while let Ok(newer) = rx.try_recv() {
                        text = newer;
                    }
                    if let Err(err) = write_atomic(&path, &text) {
                        tracing::warn!(%err, path = %path.display(), "cannot save the window state");
                    }
                }
            })
            .map_err(|err| tracing::error!(%err, "cannot start the window-state writer"))
            .ok();
        Writer { tx: Some(tx), thread }
    }

    pub fn save(&self, state: &WindowState) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(state.to_text());
        }
    }

    /// Writes what is queued and stops the thread (on exit).
    pub fn finish(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(x: i32) -> MonitorKey {
        MonitorKey::new(2560, 1440, 1.5, x, 0)
    }

    fn entry(setup: &str, m: MonitorKey, x: f32) -> Entry {
        Entry { setup: setup.to_owned(), monitor: m, offset: (x, 200.0), slab: (920.0, 336.0), maximized: false }
    }

    #[test]
    fn setup_keys_ignore_order_and_position() {
        let a = [MonitorKey::new(1920, 1080, 1.0, 0, 0), MonitorKey::new(3840, 2160, 1.5, 1920, 0)];
        let b = [MonitorKey::new(3840, 2160, 1.5, -3840, 0), MonitorKey::new(1920, 1080, 1.0, 0, 0)];
        assert_eq!(setup_key(&a), setup_key(&b));
        assert_eq!(setup_key(&a), "1920x1080@100;3840x2160@150");
    }

    #[test]
    fn round_trips_and_skips_garbage() {
        let mut s = WindowState { zoom: 1.3, entries: Vec::new() };
        s.record(entry("2560x1440@150", mon(-2560), 120.0));
        s.record(Entry { maximized: true, ..entry("2560x1440@150", mon(0), 40.0) });
        let text = s.to_text();
        assert!(text.starts_with("zoom=1.3\n"), "{text}");
        assert_eq!(WindowState::parse(&text), s);
        let noisy = format!("garbage\nzoom=abc\nentry=|||\nentry=a|b\n{text}unknown=1\n");
        assert_eq!(WindowState::parse(&noisy), s);
        assert_eq!(WindowState::parse("zoom=9").zoom, 3.0, "zoom clamps to the text-scale range");
    }

    #[test]
    fn keeps_the_eight_most_recent_and_stays_small() {
        let mut s = WindowState::default();
        for i in 0..12 {
            s.record(entry(&format!("setup-{i}-{}", "x".repeat(60)), mon(i), i as f32));
        }
        assert_eq!(s.entries.len(), MAX_ENTRIES);
        assert_eq!(s.entries[0].offset.0, 11.0, "most recent first");
        let text = s.to_text();
        assert!(text.len() <= MAX_BYTES, "{} bytes", text.len());
        s.record(entry("setup-11-x", mon(11), 5.0));
        assert_eq!(s.entries.iter().filter(|e| e.monitor == mon(11) && e.setup == "setup-11-x").count(), 1);
    }

    #[test]
    fn lookup_prefers_this_setup_then_same_geometry() {
        let mut s = WindowState::default();
        s.record(entry("A", mon(0), 100.0));
        assert!(matches!(s.lookup("A", &mon(0)), Restore::Exact { offset: (100.0, 200.0), .. }));
        assert_eq!(s.lookup("B", &mon(5000)), Restore::SizeOnly { slab: (920.0, 336.0) });
        assert_eq!(s.lookup("A", &MonitorKey::new(1920, 1080, 1.0, 0, 0)), Restore::FirstRun);
    }

    #[test]
    fn placement_restores_clamps_and_centres() {
        let work = Rect::new(0.0, 0.0, 1707.0, 960.0);
        let (r, max) =
            placement(Restore::Exact { offset: (100.0, 200.0), slab: (920.0, 336.0), maximized: true }, work);
        assert_eq!((r, max), (Rect::new(100.0, 200.0, 920.0, 336.0), true));
        // Less than half inside: centred.
        let (r, _) =
            placement(Restore::Exact { offset: (1500.0, 900.0), slab: (920.0, 336.0), maximized: false }, work);
        assert_eq!(r.x, ((1707.0f32 - 920.0) / 2.0).round());
        assert!(r.bottom() <= work.bottom() && r.right() <= work.right());
        let (r, _) = placement(Restore::SizeOnly { slab: (3000.0, 100.0) }, work);
        assert_eq!((r.w, r.h), (1707.0, 200.0), "clamped to the work area and the minimum");
        let (r, _) = placement(Restore::FirstRun, work);
        assert_eq!(r, default_window_rect(work));
    }

    #[test]
    fn writes_atomically() {
        let dir = std::env::temp_dir().join(format!("lighter-ws-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        let mut s = WindowState::default();
        s.record(entry("A", mon(0), 1.0));
        {
            let mut w = Writer::spawn(path.clone());
            w.save(&WindowState::default());
            w.save(&s);
            w.finish();
        }
        assert_eq!(load(&path), s);
        assert!(!path.with_extension("tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
