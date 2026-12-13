//! External codec plugins: WebAssembly components run by Wasmtime.
//!
//! Every `*.wasm` component in the plugin directory that implements the `codec-plugin` world of
//! `plugins/wit/lighter-plugin.wit` becomes a codec. Each `compress` call runs in a fresh store
//! with a memory cap, a fuel budget and a wall-clock deadline, and with WASI that grants no
//! files, environment, arguments, network, stdin or wall-clock time. The file arrives as bytes
//! and the result leaves as bytes, so a plugin can only see the one file it is given.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::Registry;

#[cfg(feature = "wasm-plugins")]
mod bindings;
#[cfg(feature = "wasm-plugins")]
mod cache;
#[cfg(feature = "wasm-plugins")]
mod codec;
#[cfg(feature = "wasm-plugins")]
mod info;
#[cfg(feature = "wasm-plugins")]
mod loader;
#[cfg(feature = "wasm-plugins")]
mod runtime;

const MIB: u64 = 1024 * 1024;

/// A plugin that could not be loaded.
#[derive(Debug, thiserror::Error)]
#[error("plugin {path}: {message}")]
pub struct PluginLoadError {
    pub path: PathBuf,
    pub message: String,
}

/// Per-call resource limits for external plugins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLimits {
    /// Total linear memory one call may use, across all of the component's memories.
    pub memory_bytes: u64,
    /// Fuel (roughly one unit per WebAssembly instruction) for a call on an input of up to
    /// 1 MiB; larger inputs get proportionally more (see [`PluginLimits::fuel_for`]).
    pub fuel: u64,
    /// Wall-clock budget of a call, before the per-megabyte allowance.
    pub timeout: Duration,
    /// Extra wall-clock budget per started megabyte (10^6 bytes) of input.
    pub timeout_per_mb: Duration,
}

impl Default for PluginLimits {
    fn default() -> Self {
        Self {
            memory_bytes: 512 * MIB,
            fuel: 10_000_000_000,
            timeout: Duration::from_secs(30),
            timeout_per_mb: Duration::from_secs(1),
        }
    }
}

impl PluginLimits {
    /// Fuel for a call on `input_len` bytes: `fuel × (1 + input_len / 1 MiB)`, saturating.
    pub fn fuel_for(&self, input_len: u64) -> u64 {
        let scaled = u128::from(self.fuel) * (u128::from(MIB) + u128::from(input_len)) / u128::from(MIB);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }

    /// Wall-clock budget for a call on `input_len` bytes.
    pub fn timeout_for(&self, input_len: u64) -> Duration {
        let megabytes = u32::try_from(input_len.div_ceil(1_000_000)).unwrap_or(u32::MAX);
        self.timeout.saturating_add(self.timeout_per_mb.saturating_mul(megabytes))
    }
}

/// How [`Registry::load_plugins_with`] loads plugins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginOptions {
    pub limits: PluginLimits,
    /// Where compiled plugins are cached between runs. `None` uses `$LIGHTER_PLUGIN_CACHE`,
    /// then `<plugin dir>/.cache`. Hosts should pass their cache directory (for example
    /// `<cache_dir>/plugins`) so compiled code never lands in a roaming or synced config dir.
    pub cache_dir: Option<PathBuf>,
}

pub(crate) fn load_dir(registry: &mut Registry, dir: &Path, options: &PluginOptions) -> Vec<PluginLoadError> {
    let files = match plugin_files(dir) {
        Ok(files) => files,
        Err(error) => return vec![error],
    };
    if files.is_empty() {
        return Vec::new();
    }
    #[cfg(feature = "wasm-plugins")]
    {
        loader::load_files(registry, dir, &files, options)
    }
    #[cfg(not(feature = "wasm-plugins"))]
    {
        let _ = (registry, options);
        files
            .into_iter()
            .map(|path| PluginLoadError {
                path,
                message: "this build of Lighter has no WebAssembly plugin support (built without the \
                          `wasm-plugins` feature)"
                    .into(),
            })
            .collect()
    }
}

/// `*.wasm` files directly inside `dir`, sorted by name so codec and group order is stable.
/// Hidden files are skipped; a missing directory has no plugins.
fn plugin_files(dir: &Path) -> Result<Vec<PathBuf>, PluginLoadError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(PluginLoadError {
                path: dir.to_path_buf(),
                message: format!("cannot list plugin directory: {e}"),
            });
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| PluginLoadError {
            path: dir.to_path_buf(),
            message: format!("cannot list plugin directory: {e}"),
        })?;
        let path = entry.path();
        let name = entry.file_name();
        let hidden = name.to_string_lossy().starts_with('.');
        let is_wasm = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("wasm"));
        // `metadata` follows symlinks, so a linked plugin file counts as a file.
        if !hidden && is_wasm && fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_scale_with_input() {
        let limits = PluginLimits::default();
        assert_eq!(limits.fuel_for(0), 10_000_000_000);
        assert_eq!(limits.fuel_for(MIB), 20_000_000_000);
        assert_eq!(limits.fuel_for(MIB / 2), 15_000_000_000);
        assert_eq!(limits.fuel_for(u64::MAX), u64::MAX);
        assert_eq!(limits.timeout_for(0), Duration::from_secs(30));
        assert_eq!(limits.timeout_for(1), Duration::from_secs(31));
        assert_eq!(limits.timeout_for(10_000_000), Duration::from_secs(40));
        assert!(limits.timeout_for(u64::MAX) >= Duration::from_secs(30));
    }

    #[test]
    fn plugin_files_filters_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.wasm", "A.WASM", ".hidden.wasm", "notes.txt", "c.wasm.bak"] {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        fs::create_dir(dir.path().join("dir.wasm")).unwrap();
        let names: Vec<String> = plugin_files(dir.path())
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["A.WASM", "b.wasm"]);
        assert!(plugin_files(&dir.path().join("missing")).unwrap().is_empty());
        assert!(plugin_files(&dir.path().join("b.wasm")).is_err());
    }

    #[cfg(not(feature = "wasm-plugins"))]
    #[test]
    fn without_runtime_every_plugin_reports_the_build_limitation() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.wasm"), b"\0asm").unwrap();
        let mut registry = Registry::builtin();
        let errors = registry.load_plugins(dir.path());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("wasm-plugins"));
    }
}
