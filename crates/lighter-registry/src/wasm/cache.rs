//! On-disk cache of compiled plugins, so only the first run after installing or updating a
//! plugin pays for Cranelift.
//!
//! Each entry is `<wasm-sha256>-<engine-compat>.cwasm` (the output of
//! `Component::serialize`) plus a `.sha256` sidecar written after it. Deserializing runs the
//! artifact's machine code, so an entry is only used when the sidecar names the expected wasm
//! hash and the SHA-256 of the artifact bytes; torn writes, corruption and foreign files fall
//! back to compiling. The cache sits in a user-owned directory with the same trust as the plugin
//! directory itself.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use wasmtime::Engine;
use wasmtime::component::Component;

use super::runtime::hex;

const SIDECAR_MAGIC: &str = "lighter-plugin-cache 1";
const ARTIFACT_EXT: &str = "cwasm";
const SIDECAR_EXT: &str = "sha256";
const TEMP_EXT: &str = "tmp";
/// Entries not used by any load for this long are removed.
const STALE_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Leftover temporary files from crashed writers are removed after this long.
const TEMP_STALE_AFTER: Duration = Duration::from_secs(60 * 60);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) struct DiskCache {
    dir: PathBuf,
}

/// Cache entry name for a plugin binary under an engine configuration.
pub(crate) fn key(wasm_hash: &[u8; 32], engine_compat: &str) -> String {
    format!("{}-{engine_compat}", hex(wasm_hash))
}

impl DiskCache {
    /// `explicit`, else `$LIGHTER_PLUGIN_CACHE`, else `<plugin_dir>/.cache`. `None` when the
    /// directory cannot be created; plugins still load, they just compile every run.
    pub fn open(explicit: Option<&Path>, plugin_dir: &Path) -> Option<Self> {
        let dir = explicit
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("LIGHTER_PLUGIN_CACHE").filter(|v| !v.is_empty()).map(PathBuf::from))
            .unwrap_or_else(|| plugin_dir.join(".cache"));
        match fs::create_dir_all(&dir) {
            Ok(()) => Some(Self { dir }),
            Err(e) => {
                tracing::warn!(dir = %dir.display(), "plugin compile cache unavailable: {e}");
                None
            }
        }
    }

    fn path(&self, key: &str, ext: &str) -> PathBuf {
        self.dir.join(format!("{key}.{ext}"))
    }

    /// A previously compiled component, if a valid entry exists.
    pub fn load(&self, engine: &Engine, key: &str, wasm_hash: &[u8; 32]) -> Option<Component> {
        let sidecar = fs::read_to_string(self.path(key, SIDECAR_EXT)).ok()?;
        let expected_artifact = parse_sidecar(&sidecar, wasm_hash)?;
        let artifact_path = self.path(key, ARTIFACT_EXT);
        let artifact = fs::read(&artifact_path).ok()?;
        if hex(&Sha256::digest(&artifact)) != expected_artifact {
            tracing::debug!(entry = key, "plugin cache entry does not match its checksum; recompiling");
            return None;
        }
        // SAFETY: the bytes are exactly what `store` wrote from `Component::serialize`: their
        // SHA-256 matches the sidecar written after them, which also names the wasm they were
        // compiled from. `deserialize` itself rejects artifacts from another Wasmtime version or
        // engine configuration.
        match unsafe { Component::deserialize(engine, &artifact) } {
            Ok(component) => {
                touch(&self.path(key, SIDECAR_EXT));
                Some(component)
            }
            Err(e) => {
                tracing::debug!(entry = key, "plugin cache entry rejected: {e}");
                None
            }
        }
    }

    /// Saves a compiled component. Failures only cost a recompile next run.
    pub fn store(&self, key: &str, wasm_hash: &[u8; 32], artifact: &[u8]) {
        let sidecar =
            format!("{SIDECAR_MAGIC}\nwasm {}\nartifact {}\n", hex(wasm_hash), hex(&Sha256::digest(artifact)));
        let result = self
            .write_atomic(&self.path(key, ARTIFACT_EXT), artifact)
            .and_then(|()| self.write_atomic(&self.path(key, SIDECAR_EXT), sidecar.as_bytes()));
        if let Err(e) = result {
            tracing::debug!(entry = key, "cannot write plugin cache entry: {e}");
        }
    }

    fn write_atomic(&self, target: &Path, bytes: &[u8]) -> io::Result<()> {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let temp = self.dir.join(format!("{name}.{}-{n}.{TEMP_EXT}", std::process::id()));
        let result = (|| {
            let mut file = File::create(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, target)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    /// Removes entries no load has used for [`STALE_AFTER`] and abandoned temporary files.
    /// Only names this cache writes are touched. The cache may be shared by several plugin
    /// directories, so an entry's age is that of its most recently written or loaded file.
    pub fn prune(&self, in_use: &HashSet<String>) {
        let Ok(entries) = fs::read_dir(&self.dir) else { return };
        let now = SystemTime::now();
        let age =
            |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok());
        let mut unused = HashSet::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((stem, ext)) = name.split_once('.') else { continue };
            if !is_key(stem) {
                continue;
            }
            if ext == ARTIFACT_EXT || ext == SIDECAR_EXT {
                if !in_use.contains(stem) {
                    unused.insert(stem.to_owned());
                }
            } else if ext.ends_with(TEMP_EXT) && age(&entry.path()).is_some_and(|a| a > TEMP_STALE_AFTER) {
                let _ = fs::remove_file(entry.path());
            }
        }
        for stem in unused {
            let files = [self.path(&stem, ARTIFACT_EXT), self.path(&stem, SIDECAR_EXT)];
            let youngest = files.iter().filter_map(|file| age(file)).min();
            if youngest.is_some_and(|a| a > STALE_AFTER) {
                for file in &files {
                    let _ = fs::remove_file(file);
                }
            }
        }
    }
}

/// The artifact hash recorded in a sidecar, if it is ours and names `wasm_hash`.
fn parse_sidecar(text: &str, wasm_hash: &[u8; 32]) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()? != SIDECAR_MAGIC {
        return None;
    }
    let wasm = lines.next()?.strip_prefix("wasm ")?;
    let artifact = lines.next()?.strip_prefix("artifact ")?;
    let valid_hex = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    (wasm == hex(wasm_hash) && valid_hex(artifact)).then(|| artifact.to_owned())
}

/// `<64 hex>-<16 hex>`, the shape of [`key`].
fn is_key(stem: &str) -> bool {
    let Some((wasm, compat)) = stem.split_once('-') else { return false };
    wasm.len() == 64 && compat.len() == 16 && stem.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// Marks an entry as used so pruning keeps it.
fn touch(path: &Path) {
    if let Ok(file) = File::options().append(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm::runtime;

    fn component_bytes() -> Vec<u8> {
        wat::parse_str("(component)").unwrap()
    }

    #[test]
    fn roundtrip_and_tamper_detection() {
        let rt = runtime::get().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(Some(dir.path()), dir.path()).unwrap();
        let wasm = component_bytes();
        let hash: [u8; 32] = Sha256::digest(&wasm).into();
        let key = key(&hash, &rt.compat);
        assert!(is_key(&key));
        assert!(cache.load(&rt.engine, &key, &hash).is_none());

        let component = Component::from_binary(&rt.engine, &wasm).unwrap();
        cache.store(&key, &hash, &component.serialize().unwrap());
        assert!(cache.load(&rt.engine, &key, &hash).is_some());

        // A sidecar naming another wasm is not ours to trust.
        let other = [7u8; 32];
        assert!(cache.load(&rt.engine, &key, &other).is_none());

        // Flipping one artifact byte invalidates the entry.
        let artifact = cache.path(&key, ARTIFACT_EXT);
        let mut bytes = fs::read(&artifact).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&artifact, &bytes).unwrap();
        assert!(cache.load(&rt.engine, &key, &hash).is_none());

        // A missing sidecar too.
        cache.store(&key, &hash, &component.serialize().unwrap());
        fs::remove_file(cache.path(&key, SIDECAR_EXT)).unwrap();
        assert!(cache.load(&rt.engine, &key, &hash).is_none());

        // Garbage that happens to carry a valid sidecar is rejected by deserialize.
        let junk = b"not an artifact".to_vec();
        cache.store(&key, &hash, &junk);
        assert!(cache.load(&rt.engine, &key, &hash).is_none());
    }

    #[test]
    fn prune_removes_only_stale_entries_we_own() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(Some(dir.path()), dir.path()).unwrap();
        let used = format!("{}-{}", "a".repeat(64), "b".repeat(16));
        let stale = format!("{}-{}", "c".repeat(64), "d".repeat(16));
        let fresh = format!("{}-{}", "e".repeat(64), "f".repeat(16));
        // Compiled long ago but loaded recently through another plugin directory.
        let reused = format!("{}-{}", "1".repeat(64), "2".repeat(16));
        let orphan = format!("{}-{}", "3".repeat(64), "4".repeat(16));
        let old = SystemTime::now() - Duration::from_secs(90 * 24 * 60 * 60);
        let now = SystemTime::now();
        let set_mtime =
            |path: &Path, mtime| File::options().append(true).open(path).unwrap().set_modified(mtime).unwrap();
        for (stem, artifact_time, sidecar_time) in
            [(&used, old, old), (&stale, old, old), (&fresh, now, now), (&reused, old, now)]
        {
            for (ext, mtime) in [(ARTIFACT_EXT, artifact_time), (SIDECAR_EXT, sidecar_time)] {
                let path = cache.path(stem, ext);
                fs::write(&path, b"x").unwrap();
                set_mtime(&path, mtime);
            }
        }
        fs::write(cache.path(&orphan, ARTIFACT_EXT), b"x").unwrap();
        set_mtime(&cache.path(&orphan, ARTIFACT_EXT), old);
        let old_temp = dir.path().join(format!("{stale}.{ARTIFACT_EXT}.1-0.{TEMP_EXT}"));
        let new_temp = dir.path().join(format!("{fresh}.{ARTIFACT_EXT}.1-1.{TEMP_EXT}"));
        fs::write(&old_temp, b"x").unwrap();
        set_mtime(&old_temp, old);
        fs::write(&new_temp, b"x").unwrap();
        let foreign = dir.path().join("readme.txt");
        fs::write(&foreign, b"keep").unwrap();
        set_mtime(&foreign, old);

        cache.prune(&HashSet::from([used.clone()]));
        assert!(cache.path(&used, ARTIFACT_EXT).exists());
        assert!(cache.path(&fresh, SIDECAR_EXT).exists());
        assert!(cache.path(&reused, ARTIFACT_EXT).exists() && cache.path(&reused, SIDECAR_EXT).exists());
        assert!(!cache.path(&stale, ARTIFACT_EXT).exists());
        assert!(!cache.path(&stale, SIDECAR_EXT).exists());
        assert!(!cache.path(&orphan, ARTIFACT_EXT).exists());
        assert!(!old_temp.exists() && new_temp.exists());
        assert!(foreign.exists());
    }

    #[test]
    fn sidecar_parsing_is_strict() {
        let hash = [1u8; 32];
        let good = format!("{SIDECAR_MAGIC}\nwasm {}\nartifact {}\n", hex(&hash), "0".repeat(64));
        assert!(parse_sidecar(&good, &hash).is_some());
        assert!(parse_sidecar(&good.replace("cache 1", "cache 2"), &hash).is_none());
        assert!(parse_sidecar(&format!("{SIDECAR_MAGIC}\nwasm {}\nartifact zz\n", hex(&hash)), &hash).is_none());
        assert!(parse_sidecar("", &hash).is_none());
    }
}
