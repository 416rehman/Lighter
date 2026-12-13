use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use lighter_plugin_sdk::{CodecError, ProgressSink};

/// A private working directory inside the input's scratch directory, removed on drop.
pub(crate) struct JobDir {
    path: PathBuf,
}

impl JobDir {
    pub(crate) fn new(parent: &Path) -> Result<Self, CodecError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("lighter-docs-{}-{n}-{nanos:08x}", std::process::id()));
        std::fs::create_dir_all(&path)
            .map_err(|e| CodecError::Io(format!("cannot create working directory {}: {e}", path.display())))?;
        Ok(Self { path })
    }

    pub(crate) fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for JobDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn check_cancel(sink: &dyn ProgressSink) -> Result<(), CodecError> {
    if sink.is_cancelled() { Err(CodecError::Cancelled) } else { Ok(()) }
}

/// Maps progress of one stage onto its slice of the overall 0-100 range.
pub(crate) struct Stage<'a> {
    sink: &'a dyn ProgressSink,
    from: f64,
    to: f64,
}

impl<'a> Stage<'a> {
    pub(crate) fn new(sink: &'a dyn ProgressSink, from: u8, to: u8) -> Self {
        sink.progress(from);
        Self { sink, from: f64::from(from), to: f64::from(to) }
    }

    pub(crate) fn report(&self, done: u64, total: u64) {
        let fraction = if total == 0 { 1.0 } else { (done as f64 / total as f64).clamp(0.0, 1.0) };
        self.sink.progress((self.from + (self.to - self.from) * fraction).round() as u8);
    }
}

/// FNV-1a, used for deterministic subset tags and document IDs (not for security).
pub(crate) fn fnv1a64(data: &[u8], seed: u64) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325u64 ^ seed, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// ASCII case-insensitive suffix test.
pub(crate) fn ends_with_ignore_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len() && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// Lowercase extension of a package part name (`word/media/Image1.PNG` → `png`).
pub(crate) fn part_extension(name: &str) -> String {
    let file = name.rsplit('/').next().unwrap_or(name);
    match file.rfind('.') {
        Some(i) if i + 1 < file.len() => file[i + 1..].to_ascii_lowercase(),
        _ => String::new(),
    }
}
