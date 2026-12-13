//! Turns plugin files into registered codecs.

use std::collections::HashSet;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use wasmtime::component::Component;

use super::bindings::{CodecPluginPre, PluginInfo};
use super::cache::{self, DiskCache};
use super::codec::{self, WasmCodec};
use super::info::{self, PluginStatics};
use super::runtime::{self, CallLimits, HostState, Runtime};
use super::{PluginLimits, PluginLoadError, PluginOptions};
use crate::Registry;

/// Larger files are not plausible plugins and are refused before reading them.
const MAX_PLUGIN_BYTES: u64 = 256 * 1024 * 1024;
/// `info()` only builds a small record; it gets a tighter budget than `compress`.
const INFO_MEMORY: u64 = 256 * 1024 * 1024;
const INFO_FUEL: u64 = 2_000_000_000;
const INFO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_GROUPS: usize = 256;

/// A compiled, validated plugin. Shared by every registry in the process that loads the same
/// binary, so compilation, the `info()` call and the leaked descriptions happen once.
pub(crate) struct LoadedPlugin {
    pub pre: CodecPluginPre<HostState>,
    pub info: &'static PluginStatics,
    pub cache_key: String,
}

pub(crate) fn load_files(
    registry: &mut Registry,
    dir: &Path,
    files: &[PathBuf],
    options: &PluginOptions,
) -> Vec<PluginLoadError> {
    let rt = match runtime::get() {
        Ok(rt) => rt,
        Err(message) => {
            return files.iter().map(|path| PluginLoadError { path: path.clone(), message: message.clone() }).collect();
        }
    };
    let cache = DiskCache::open(options.cache_dir.as_deref(), dir);
    let mut errors = Vec::new();
    let mut in_use = HashSet::new();
    for path in files {
        let started = Instant::now();
        let (plugin, origin) = match load_file(rt, cache.as_ref(), path, &options.limits) {
            Ok(loaded) => loaded,
            Err(message) => {
                tracing::warn!(path = %path.display(), "plugin not loaded: {message}");
                errors.push(PluginLoadError { path: path.clone(), message });
                continue;
            }
        };
        in_use.insert(plugin.cache_key.clone());
        if let Err(message) = check_against(registry, plugin.info) {
            tracing::warn!(path = %path.display(), "plugin not loaded: {message}");
            errors.push(PluginLoadError { path: path.clone(), message });
            continue;
        }
        let id = plugin.info.id;
        if registry.push_codec(Arc::new(WasmCodec::new(plugin, options.limits.clone())), true).is_none() {
            let message = format!("cannot be added: the registry already holds {} codecs", registry.codecs().len());
            errors.push(PluginLoadError { path: path.clone(), message });
            continue;
        }
        tracing::info!(
            plugin = id,
            path = %path.display(),
            origin,
            ms = started.elapsed().as_millis() as u64,
            "loaded WebAssembly plugin"
        );
    }
    if let Some(cache) = cache {
        cache.prune(&in_use);
    }
    errors
}

fn load_file(
    rt: &Runtime,
    cache: Option<&DiskCache>,
    path: &Path,
    limits: &PluginLimits,
) -> Result<(Arc<LoadedPlugin>, &'static str), String> {
    let size = fs::metadata(path).map_err(|e| format!("cannot read: {e}"))?.len();
    if size > MAX_PLUGIN_BYTES {
        return Err(format!(
            "is {}; plugins larger than {} are not loaded",
            lighter_plugin_sdk::bytesize::format_si(size),
            lighter_plugin_sdk::bytesize::format_si(MAX_PLUGIN_BYTES)
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("cannot read: {e}"))?;
    check_header(&bytes)?;
    let hash: [u8; 32] = Sha256::digest(&bytes).into();
    if let Some(plugin) = rt.loaded.lock().unwrap_or_else(PoisonError::into_inner).get(&hash) {
        return Ok((Arc::clone(plugin), "memory"));
    }

    let key = cache::key(&hash, &rt.compat);
    let (component, origin) = match cache.and_then(|c| c.load(&rt.engine, &key, &hash)) {
        Some(component) => (component, "disk cache"),
        None => {
            let component = Component::from_binary(&rt.engine, &bytes)
                .map_err(|e| format!("is not a valid WebAssembly component: {e:#}"))?;
            if let Some(cache) = cache {
                match component.serialize() {
                    Ok(artifact) => cache.store(&key, &hash, &artifact),
                    Err(e) => tracing::debug!(path = %path.display(), "cannot serialize compiled plugin: {e:#}"),
                }
            }
            (component, "compiled")
        }
    };
    drop(bytes);

    let instance_pre = rt.linker.instantiate_pre(&component).map_err(|e| {
        format!("cannot be linked: {e:#}; plugins may import only WASI 0.2 interfaces and `lighter:plugin/host`")
    })?;
    let pre = CodecPluginPre::new(instance_pre).map_err(|e| {
        format!("does not implement the `lighter:plugin/codec-plugin@1.0.0` world ({e:#}); build it against plugins/wit/lighter-plugin.wit")
    })?;
    let label = format!("plugin {}", path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default());
    let raw = read_info(rt, &pre, limits, &label)?;
    let info = info::validate(raw)?;
    let plugin = Arc::new(LoadedPlugin { pre, info, cache_key: key });
    let mut loaded = rt.loaded.lock().unwrap_or_else(PoisonError::into_inner);
    Ok((Arc::clone(loaded.entry(hash).or_insert(plugin)), origin))
}

/// Tells core modules and non-wasm files apart from components with a precise message.
fn check_header(bytes: &[u8]) -> Result<(), String> {
    match bytes.get(..8) {
        Some([0, b'a', b's', b'm', _, _, 1, 0]) => Ok(()),
        Some([0, b'a', b's', b'm', _, _, 0, 0]) => Err(
            "is a core WebAssembly module, not a component; build it for the `wasm32-wasip2` target (see plugins/README.md)"
                .into(),
        ),
        _ => Err("is not a WebAssembly component (it does not start with the `\\0asm` header)".into()),
    }
}

fn read_info(
    rt: &Runtime,
    pre: &CodecPluginPre<HostState>,
    limits: &PluginLimits,
    label: &str,
) -> Result<PluginInfo, String> {
    let call = CallLimits {
        memory: limits.memory_bytes.min(INFO_MEMORY),
        fuel: limits.fuel.min(INFO_FUEL),
        timeout: limits.timeout.min(INFO_TIMEOUT),
    };
    let describe = || {
        let mut store = rt.new_store(label.into(), &call, None);
        let _running = rt.begin_call();
        let result = pre.instantiate(&mut store).and_then(|plugin| plugin.lighter_plugin_codec().call_info(&mut store));
        result.map_err(|e| codec::call_failure(&store, &call, e))
    };
    runtime::off_async_worker(|| {
        catch_unwind(AssertUnwindSafe(describe)).unwrap_or_else(|panic| Err(codec::host_panic(label, &*panic)))
    })
    .map_err(|e| format!("failed to describe itself: {e}"))
}

/// Ids must not shadow anything already registered: codec ids, group ids and parameter keys
/// share the CLI's `--{scope}.{key}` namespace.
fn check_against(registry: &Registry, info: &PluginStatics) -> Result<(), String> {
    if info.id == info.group_id {
        return Err(format!("codec id and group id are both `{}`; a codec needs its own id", info.id));
    }
    if let Some(existing) = registry.codec_by_id(info.id) {
        let owner = if existing.external { "another plugin" } else { "a built-in codec" };
        return Err(format!("codec id `{}` is already used by {owner}", info.id));
    }
    if registry.group_by_id(info.id).is_some() {
        return Err(format!("codec id `{}` is already the id of a group", info.id));
    }
    if registry.codec_by_id(info.group_id).is_some() {
        return Err(format!("group id `{}` is already the id of a codec", info.group_id));
    }
    match registry.group_by_id(info.group_id) {
        Some(group) => {
            for param in info.params {
                let clash = group.schema.iter().find(|g| g.key == param.key);
                if clash.is_some_and(|g| std::mem::discriminant(&g.kind) != std::mem::discriminant(&param.kind)) {
                    return Err(format!(
                        "parameter `{}` has a different type than the `{}` group's `{}`",
                        param.key, group.id, param.key
                    ));
                }
            }
        }
        // Group ids are the u8 cell `group_id`.
        None if registry.groups().len() >= MAX_GROUPS => {
            return Err(format!(
                "cannot add group `{}`: all {MAX_GROUPS} groups are in use; use an existing group",
                info.group_id
            ));
        }
        None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::ParamDef;

    #[test]
    fn header_classification() {
        let component = wat::parse_str("(component)").unwrap();
        let module = wat::parse_str("(module)").unwrap();
        assert!(check_header(&component).is_ok());
        assert!(check_header(&module).unwrap_err().contains("core WebAssembly module"));
        assert!(check_header(b"PK\x03\x04 not wasm").unwrap_err().contains("not a WebAssembly component"));
        assert!(check_header(b"\0as").is_err());
    }

    fn statics(id: &'static str, group_id: &'static str, params: &'static [ParamDef]) -> PluginStatics {
        PluginStatics { id, group_id, display_name: "X", extensions: &[], params }
    }

    #[test]
    fn plugins_cannot_shadow_registered_scopes() {
        use lighter_plugin_sdk::ParamKind;
        const LEVEL: &[ParamDef] = &[ParamDef::new(
            "level",
            "LEVEL",
            ParamKind::Number { min: 0.0, max: 9.0, step: 1.0, default: 5.0, unit: "" },
        )];
        const LEVEL_FLAG: &[ParamDef] = &[ParamDef::new("level", "LEVEL", ParamKind::Bool { default: true })];

        let mut registry = Registry::builtin();
        registry.push_group("fonts", "Fonts", [0.1; 3], LEVEL);
        assert!(check_against(&registry, &statics("woff", "fonts", LEVEL)).is_ok());
        assert!(check_against(&registry, &statics("woff", "misc", LEVEL_FLAG)).is_ok());

        let cases = [
            (statics("same", "same", &[]), "both `same`"),
            (statics("misc", "misc-plus", &[]), "already the id of a group"),
            (statics("woff", "fonts", LEVEL_FLAG), "different type"),
        ];
        for (info, needle) in cases {
            let err = check_against(&registry, &info).unwrap_err();
            assert!(err.contains(needle), "{err}");
        }

        while registry.groups().len() < MAX_GROUPS {
            let id = format!("g{}", registry.groups().len());
            registry.push_group(Box::leak(id.into_boxed_str()), "G", [0.1; 3], &[]);
        }
        assert!(
            check_against(&registry, &statics("woff", "brand-new", &[])).unwrap_err().contains("groups are in use")
        );
        assert!(check_against(&registry, &statics("woff", "fonts", &[])).is_ok());
    }
}
