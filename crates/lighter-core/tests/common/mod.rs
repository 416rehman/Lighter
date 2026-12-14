//! Test codecs registered into the test binary's registry, and helpers.
//!
//! Formats (all start with a 4-byte magic so `sniff` routes them):
//! - `LTST` (`.ltst`): run-length encoded on output; decodes back to the input.
//! - `LCNV` (`.lcnv`): same, but the output format is `.lcvx`.
//! - `LTUN` (`.ltun`): size follows `__quality`/`__scale`; score falls with quality.
//! - `LGRW` (`.lgrw`): output is larger than the input (zero-regression).
//! - `LPNC` (`.lpnc`): the encoder panics.
//! - `LSLW` (`.lslw`): takes up to 5 s, polls cancellation, reports progress and a preview. When
//!   cancelled it returns `Cancelled`, or a tool failure when its fifth byte is `T` (as a codec
//!   whose tool was stopped might).
//! - `LCFG` (`.lcfg`): records the `__threads` and `__preview_px` it ran with; sends a preview of
//!   the requested size; output is the first half of the input.
//! - `LFIL` (`.lfil`): like `LTST`, but writes its result to a file in its scratch directory.
//! - `LESC` (`.lesc`): a broken codec that hands back the input file itself as its result.
//! - `LMXI`/`LMXD`/`LMXM` (`.lmxi`, `.lmxd`, `.lmxm`; images, docs, misc): like `LCFG` for the
//!   mixed-batch test, recording into `MIX_SEEN`, `MIX_RUNNING_THREADS` and `MIX_MAX_THREADS`;
//!   the preview they send is twice the requested edge, so the core must downscale it.
//! - `LFMT` (`.lfmt`): has a `format` parameter (Auto, Keep, LFMT, LFMX, LFMY); Auto and LFMX
//!   write `.lfmx`, and so does LFMY, which it offers but cannot write (like JPEG asked for a
//!   picture with transparency). Reports 800 × 600 px, fitted into `__max_width` ×
//!   `__max_height` when those allow at least 100 px, and records what it was asked in `FMT_SEEN`.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use lighter_core::paths::Paths;
use lighter_core::scheduler::PoolSizes;
use lighter_core::session::{Engine, EngineOptions};
use lighter_plugin_sdk::common::reserved;
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ParamKind, ParamValue, Preview, ProgressSink,
    ResolvedConfig,
};
use lighter_registry::BuiltinCodec;

pub static RLE_CALLS: AtomicUsize = AtomicUsize::new(0);

pub fn rle_encode(magic: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = magic.to_vec();
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        let mut n = 1;
        while i + n < data.len() && data[i + n] == b && n < 255 {
            n += 1;
        }
        out.push(n as u8);
        out.push(b);
        i += n;
    }
    out
}

pub fn rle_decode(data: &[u8]) -> Vec<u8> {
    let mut out = data[..4].to_vec();
    for &[count, byte] in data[4..].as_chunks::<2>().0 {
        out.extend(std::iter::repeat_n(byte, count as usize));
    }
    out
}

/// A compressible sample: magic + runs of bytes.
pub fn sample(magic: &[u8], seed: u8, runs: usize) -> Vec<u8> {
    let mut v = magic.to_vec();
    for r in 0..runs {
        v.extend(std::iter::repeat_n(seed.wrapping_add(r as u8), 40 + (r % 7)));
    }
    v
}

struct Rle {
    id: &'static str,
    magic: &'static [u8; 4],
    exts: &'static [&'static str],
    out_ext: &'static str,
}

impl CodecPlugin for Rle {
    fn id(&self) -> &'static str {
        self.id
    }
    fn group_id(&self) -> &'static str {
        "images"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(self.magic) { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        self.exts
    }
    fn compress(
        &self,
        input: &InputSource,
        _c: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        RLE_CALLS.fetch_add(1, Ordering::SeqCst);
        let data = input.read_all(1 << 30)?;
        if data.len() < 4 {
            return Err(CodecError::Corrupt("too short".into()));
        }
        sink.progress(50);
        sink.preview(Preview::Rgba { width: 2, height: 1, pixels: &[200, 200, 200, 255, 100, 100, 100, 255] });
        Ok(OutputMeta::bytes(rle_encode(self.magic, &data[4..]), self.out_ext).with_ssimulacra2(99.0))
    }
}

static LTST: Rle = Rle { id: "ltst", magic: b"LTST", exts: &["ltst"], out_ext: "ltst" };
static LCNV: Rle = Rle { id: "lcnv", magic: b"LCNV", exts: &["lcnv"], out_ext: "lcvx" };

pub struct Tunable;

impl CodecPlugin for Tunable {
    fn id(&self) -> &'static str {
        "ltun"
    }
    fn group_id(&self) -> &'static str {
        "images"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(b"LTUN") { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["ltun"]
    }
    fn supports_quality_search(&self) -> bool {
        true
    }
    fn compress(
        &self,
        input: &InputSource,
        c: &ResolvedConfig,
        _s: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        let q = c.quality_override().unwrap_or(90.0);
        let s = c.scale_override().unwrap_or(1.0);
        let len = ((input.len() as f64) * (q / 100.0) * s * s).max(8.0) as usize;
        let mut out = b"LTUN".to_vec();
        out.resize(len, 0);
        let mut meta = OutputMeta::bytes(out, "ltun").with_ssimulacra2((30.0 + 0.7 * q) as f32);
        if s < 1.0 {
            meta = meta.with_dimensions((1000.0 * s) as u32, (1000.0 * s) as u32);
        }
        Ok(meta)
    }
}

struct Grow;

impl CodecPlugin for Grow {
    fn id(&self) -> &'static str {
        "lgrw"
    }
    fn group_id(&self) -> &'static str {
        "docs"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(b"LGRW") { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["lgrw"]
    }
    fn compress(
        &self,
        input: &InputSource,
        _c: &ResolvedConfig,
        _s: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        let mut data = input.read_all(1 << 30)?.into_owned();
        data.extend_from_slice(&[0; 10]);
        Ok(OutputMeta::bytes(data, ""))
    }
}

struct Panics;

impl CodecPlugin for Panics {
    fn id(&self) -> &'static str {
        "lpnc"
    }
    fn group_id(&self) -> &'static str {
        "docs"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(b"LPNC") { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["lpnc"]
    }
    fn compress(&self, _i: &InputSource, _c: &ResolvedConfig, _s: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
        panic!("malformed chunk table")
    }
}

pub static SLOW_STARTED: AtomicUsize = AtomicUsize::new(0);

struct Slow;

impl CodecPlugin for Slow {
    fn id(&self) -> &'static str {
        "lslw"
    }
    fn group_id(&self) -> &'static str {
        "audio"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(b"LSLW") { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["lslw"]
    }
    fn compress(
        &self,
        input: &InputSource,
        _c: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        SLOW_STARTED.fetch_add(1, Ordering::SeqCst);
        sink.preview(Preview::Waveform { peaks: &[1, 2, 3] });
        for step in 0..100u8 {
            sink.wait_if_paused();
            if sink.is_cancelled() {
                return Err(match input.header().get(4) {
                    Some(b'T') => CodecError::Tool("the encoder exited with code 255".into()),
                    _ => CodecError::Cancelled,
                });
            }
            sink.progress(step);
            std::thread::sleep(Duration::from_millis(50));
        }
        let data = input.read_all(1 << 20)?;
        Ok(OutputMeta::bytes(data[..data.len() / 2].to_vec(), ""))
    }
}

/// `(input name, __threads, __preview_px)` of every `LCFG` run.
pub static CFG_SEEN: Mutex<Vec<(String, usize, Option<u32>)>> = Mutex::new(Vec::new());
/// Threads held by `LCFG` jobs running right now, and the most ever held at once.
pub static CFG_RUNNING_THREADS: AtomicUsize = AtomicUsize::new(0);
pub static CFG_MAX_THREADS: AtomicUsize = AtomicUsize::new(0);

struct Configured;

impl CodecPlugin for Configured {
    fn id(&self) -> &'static str {
        "lcfg"
    }
    fn group_id(&self) -> &'static str {
        "misc"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(b"LCFG") { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["lcfg"]
    }
    fn compress(
        &self,
        input: &InputSource,
        c: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        let threads = c.thread_budget();
        let edge = c.preview_long_edge();
        CFG_SEEN.lock().unwrap().push((input.name().to_owned(), threads, edge));
        let now = CFG_RUNNING_THREADS.fetch_add(threads, Ordering::SeqCst) + threads;
        CFG_MAX_THREADS.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(10));
        if let Some(edge) = edge {
            let (w, h) = (edge, edge / 2);
            let pixels = vec![128u8; (w * h * 4) as usize];
            sink.preview(Preview::Rgba { width: w, height: h, pixels: &pixels });
        }
        CFG_RUNNING_THREADS.fetch_sub(threads, Ordering::SeqCst);
        let data = input.read_all(1 << 20)?;
        Ok(OutputMeta::bytes(data[..data.len() / 2].to_vec(), ""))
    }
}

/// `(input name, __threads, __preview_px)` of every `LMX*` run.
pub static MIX_SEEN: Mutex<Vec<(String, usize, Option<u32>)>> = Mutex::new(Vec::new());
/// Threads held by `LMX*` jobs running right now, and the most ever held at once.
pub static MIX_RUNNING_THREADS: AtomicUsize = AtomicUsize::new(0);
pub static MIX_MAX_THREADS: AtomicUsize = AtomicUsize::new(0);

struct Mixed {
    id: &'static str,
    group: &'static str,
    magic: &'static [u8; 4],
    exts: &'static [&'static str],
}

impl CodecPlugin for Mixed {
    fn id(&self) -> &'static str {
        self.id
    }
    fn group_id(&self) -> &'static str {
        self.group
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(self.magic) { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        self.exts
    }
    fn compress(
        &self,
        input: &InputSource,
        c: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        let threads = c.thread_budget();
        let edge = c.preview_long_edge();
        MIX_SEEN.lock().unwrap().push((input.name().to_owned(), threads, edge));
        let now = MIX_RUNNING_THREADS.fetch_add(threads, Ordering::SeqCst) + threads;
        MIX_MAX_THREADS.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(15));
        if let Some(edge) = edge {
            let (w, h) = (edge * 2, edge);
            sink.preview(Preview::Rgba { width: w, height: h, pixels: &vec![90u8; (w * h * 4) as usize] });
        }
        MIX_RUNNING_THREADS.fetch_sub(threads, Ordering::SeqCst);
        let data = input.read_all(1 << 20)?;
        Ok(OutputMeta::bytes(data[..data.len() / 2].to_vec(), ""))
    }
}

static LMXI: Mixed = Mixed { id: "lmxi", group: "images", magic: b"LMXI", exts: &["lmxi"] };
static LMXD: Mixed = Mixed { id: "lmxd", group: "docs", magic: b"LMXD", exts: &["lmxd"] };
static LMXM: Mixed = Mixed { id: "lmxm", group: "misc", magic: b"LMXM", exts: &["lmxm"] };

/// What one `LFMT` run was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FmtRequest {
    pub max_dimensions: Option<(u32, u32)>,
    pub keep_orientation: bool,
    pub preview: bool,
    pub max_size: bool,
}

pub static FMT_SEEN: Mutex<Vec<FmtRequest>> = Mutex::new(Vec::new());

const LFMT_FORMAT: ParamDef = ParamDef::new(
    "format",
    "FORMAT",
    ParamKind::Enum { options: &["Auto", "Keep", "LFMT", "LFMX", "LFMY"], default_idx: 0 },
);

struct Formats;

impl CodecPlugin for Formats {
    fn id(&self) -> &'static str {
        "lfmt"
    }
    fn group_id(&self) -> &'static str {
        "misc"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(b"LFMT") { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        std::slice::from_ref(&LFMT_FORMAT)
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["lfmt"]
    }
    fn compress(
        &self,
        input: &InputSource,
        c: &ResolvedConfig,
        _s: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        FMT_SEEN.lock().unwrap().push(FmtRequest {
            max_dimensions: c.max_dimensions(),
            keep_orientation: c.preserve_orientation_tag(),
            preview: c.get(reserved::PREVIEW_PX).is_some(),
            max_size: c.get("max_size").is_some(),
        });
        let ext = match c.get("format") {
            Some(ParamValue::Enum(1 | 2)) => "lfmt",
            _ => "lfmx",
        };
        let (w, h) = match c.max_dimensions() {
            Some((w, h)) if w >= 100 && h >= 100 => (w.min(800), h.min(600)),
            _ => (800, 600),
        };
        let data = input.read_all(1 << 30)?;
        Ok(OutputMeta::bytes(rle_encode(b"LFMT", &data[4..]), ext).with_dimensions(w, h).with_ssimulacra2(90.0))
    }
}

struct FileOutput;

impl CodecPlugin for FileOutput {
    fn id(&self) -> &'static str {
        "lfil"
    }
    fn group_id(&self) -> &'static str {
        "misc"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(b"LFIL") { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["lfil"]
    }
    fn compress(
        &self,
        input: &InputSource,
        _c: &ResolvedConfig,
        _s: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        let data = input.read_all(1 << 30)?;
        let out = input.scratch().join("result.lfil");
        std::fs::write(&out, rle_encode(b"LFIL", &data[4..]))?;
        Ok(OutputMeta::file(out, "lfil"))
    }
}

struct Escapes;

impl CodecPlugin for Escapes {
    fn id(&self) -> &'static str {
        "lesc"
    }
    fn group_id(&self) -> &'static str {
        "misc"
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if header.starts_with(b"LESC") { 200 } else { 0 }
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["lesc"]
    }
    fn compress(
        &self,
        input: &InputSource,
        _c: &ResolvedConfig,
        _s: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        let path = input.path().ok_or_else(|| CodecError::Unsupported("disk files only".into()))?;
        Ok(OutputMeta::file(path.to_path_buf(), ""))
    }
}

lighter_registry::inventory::submit! { BuiltinCodec(&Configured) }
lighter_registry::inventory::submit! { BuiltinCodec(&FileOutput) }
lighter_registry::inventory::submit! { BuiltinCodec(&Escapes) }
lighter_registry::inventory::submit! { BuiltinCodec(&LTST) }
lighter_registry::inventory::submit! { BuiltinCodec(&LCNV) }
lighter_registry::inventory::submit! { BuiltinCodec(&Tunable) }
lighter_registry::inventory::submit! { BuiltinCodec(&Grow) }
lighter_registry::inventory::submit! { BuiltinCodec(&Panics) }
lighter_registry::inventory::submit! { BuiltinCodec(&Slow) }
lighter_registry::inventory::submit! { BuiltinCodec(&LMXI) }
lighter_registry::inventory::submit! { BuiltinCodec(&LMXD) }
lighter_registry::inventory::submit! { BuiltinCodec(&LMXM) }
lighter_registry::inventory::submit! { BuiltinCodec(&Formats) }

/// An engine whose config, data and cache live under `root`.
pub fn engine(root: &Path) -> Engine {
    let options = EngineOptions {
        paths: Some(Paths::rooted(root.join("lighter-home"))),
        load_plugins: false,
        global: Some(lighter_core::config::GlobalDefaults::new()),
        pools: Some(PoolSizes { compute_threads: 4, io_threads: 4 }),
        ..EngineOptions::default()
    };
    Engine::new(options).expect("engine starts")
}

pub fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&p, bytes).unwrap();
    p
}

pub fn digest(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

pub fn file_digest(p: &Path) -> u64 {
    digest(&std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display())))
}

/// Sorted file names in `dir` (non-recursive).
pub fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

/// Permanently removes items this test moved to the OS trash (only items from `dir`).
pub fn purge_trash_from(dir: &Path) {
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    {
        let key = lighter_core::paths::path_key(dir);
        let Ok(items) = trash::os_limited::list() else { return };
        let ours: Vec<_> = items
            .into_iter()
            .filter(|i| {
                lighter_core::paths::is_same_or_ancestor(&key, &lighter_core::paths::path_key(&i.original_parent))
            })
            .collect();
        if !ours.is_empty() {
            let _ = trash::os_limited::purge_all(ours);
        }
    }
    #[cfg(target_os = "macos")]
    let _ = dir;
}
