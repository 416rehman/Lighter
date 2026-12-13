//! A loaded plugin as a [`CodecPlugin`].

use std::any::Any;
use std::borrow::Cow;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use lighter_plugin_sdk::bytesize::{format_count_grouped, format_si};
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ParamValue, ProgressSink, ResolvedConfig, SNIFF_LEN,
    common,
};
use wasmtime::{Store, Trap};

use super::PluginLimits;
use super::bindings::{CodecPlugin as Instance, ConfigEntry, ConfigValue, GuestError, Output};
use super::info::clean_text;
use super::loader::LoadedPlugin;
use super::runtime::{self, CallLimits, HostState, Interruption, LimitHit, Runtime, SinkRef};

/// `sniff` runs for every discovered file, so it gets a small budget and pooled instances.
const SNIFF_FUEL: u64 = 100_000_000;
const SNIFF_TIMEOUT: Duration = Duration::from_secs(2);
const SNIFF_MEMORY: u64 = 64 * 1024 * 1024;
/// Pooled sniff instances are replaced after this many calls so leaks inside a plugin cannot
/// accumulate up to the memory cap.
const SNIFF_RECYCLE_AFTER: u32 = 1024;
const SNIFF_MAX_IDLE: usize = 64;
/// Consecutive sniff failures after which a plugin stops being asked, so a broken plugin cannot
/// slow down discovery of every file.
const SNIFF_MAX_FAILURES: u32 = 4;

const MESSAGE_LIMIT: usize = 400;
const MAX_NOTES: usize = 16;
const NOTE_LIMIT: usize = 200;
const MAX_EXTENSION: usize = 16;

pub(crate) struct WasmCodec {
    plugin: Arc<LoadedPlugin>,
    /// `plugin jsonl`, for messages.
    label: Arc<str>,
    limits: PluginLimits,
    sniffer: Sniffer,
}

impl WasmCodec {
    pub fn new(plugin: Arc<LoadedPlugin>, limits: PluginLimits) -> Self {
        let label = format!("plugin {}", plugin.info.id).into();
        Self { plugin, label, limits, sniffer: Sniffer::default() }
    }

    /// One `compress` call in a fresh store.
    fn run_compress(
        &self,
        rt: &Runtime,
        data: &[u8],
        input: &InputSource,
        entries: &[ConfigEntry],
        limits: &CallLimits,
        sink: &dyn ProgressSink,
    ) -> Result<Output, CodecError> {
        // The WIT contract promises a base name; hosts may build inputs from client-supplied names.
        let file_name = input.name().rsplit(['/', '\\']).next().unwrap_or_default();
        // SAFETY: `store` is local to this function and dropped before it returns, so `sink`
        // outlives every host callback that can reach it.
        let sink_ref = unsafe { SinkRef::new(sink) };
        let mut store = rt.new_store(Arc::clone(&self.label), limits, Some(sink_ref));
        let _running = rt.begin_call();
        let result = self
            .plugin
            .pre
            .instantiate(&mut store)
            .and_then(|plugin| plugin.lighter_plugin_codec().call_compress(&mut store, data, file_name, entries));
        let output = match result {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return Err(guest_error(&self.label, error)),
            Err(error) => return Err(call_failure(&store, limits, error)),
        };
        let captured = store.data().call.output.text();
        if !captured.is_empty() {
            tracing::debug!(plugin = self.plugin.info.id, file = input.name(), "plugin output: {captured}");
        }
        Ok(output)
    }
}

/// The whole input, refused up front when it cannot fit the plugin's memory. In-memory inputs
/// are lent, not copied; files are read with the cap enforced even if they grow meanwhile.
fn read_input<'a>(input: &'a InputSource, cap: u64, label: &str) -> Result<Cow<'a, [u8]>, CodecError> {
    let too_large = |len: u64| {
        CodecError::LimitExceeded(format!(
            "{} is {}; {label} works in memory and is limited to {}",
            input.name(),
            format_si(len),
            format_si(cap)
        ))
    };
    if input.len() >= cap {
        return Err(too_large(input.len()));
    }
    if let Some(bytes) = input.bytes() {
        return Ok(Cow::Borrowed(bytes));
    }
    let len = usize::try_from(input.len()).map_err(|_| too_large(input.len()))?;
    let mut data = Vec::with_capacity(len);
    input.open()?.take(cap).read_to_end(&mut data)?;
    if data.len() as u64 >= cap {
        return Err(too_large(data.len() as u64));
    }
    Ok(Cow::Owned(data))
}

/// A panic that escaped Wasmtime or the WASI host while serving a plugin call.
pub(crate) fn host_panic(label: &str, panic: &(dyn Any + Send)) -> CodecError {
    let detail = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no details");
    tracing::warn!(plugin = label, "plugin host panicked: {detail}");
    CodecError::Other(format!("{label} failed: the plugin host stopped unexpectedly ({})", clean_text(detail, 200)))
}

impl CodecPlugin for WasmCodec {
    fn id(&self) -> &'static str {
        self.plugin.info.id
    }

    fn group_id(&self) -> &'static str {
        self.plugin.info.group_id
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        self.sniffer.sniff(&self.plugin, &self.label, self.limits.memory_bytes, header)
    }

    fn config_schema(&self) -> &'static [ParamDef] {
        self.plugin.info.params
    }

    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        if sink.is_cancelled() {
            return Err(CodecError::Cancelled);
        }
        let cap = self.limits.memory_bytes;
        let data = read_input(input, cap, &self.label)?;
        let entries = config_entries(config, self.plugin.info.params);
        let rt = runtime::get().map_err(CodecError::Other)?;
        let limits = CallLimits {
            memory: cap,
            fuel: self.limits.fuel_for(input.len()),
            timeout: self.limits.timeout_for(input.len()),
        };
        let output = runtime::off_async_worker(|| {
            catch_unwind(AssertUnwindSafe(|| self.run_compress(rt, &data, input, &entries, &limits, sink)))
                .unwrap_or_else(|panic| Err(host_panic(&self.label, &*panic)))
        })?;
        drop(data);
        finish(output, input, &self.label)
    }

    fn display_name(&self) -> &'static str {
        self.plugin.info.display_name
    }

    fn extensions(&self) -> &'static [&'static str] {
        self.plugin.info.extensions
    }
}

/// Every declared parameter (default when unset), the common parameters, then anything else
/// the cascade resolved. Solver keys (`__*`) are internal and never sent.
fn config_entries(config: &ResolvedConfig, params: &[ParamDef]) -> Vec<ConfigEntry> {
    let mut entries: Vec<ConfigEntry> = Vec::with_capacity(common::COMMON.len() + params.len() + config.len());
    for def in common::COMMON.iter().chain(params) {
        entries.push(ConfigEntry { key: def.key.to_owned(), value: to_guest(config.value(def)) });
    }
    for (key, value) in config.iter() {
        if !key.starts_with("__") && !entries.iter().any(|e| e.key == key) {
            entries.push(ConfigEntry { key: key.to_owned(), value: to_guest(value) });
        }
    }
    entries
}

fn to_guest(value: ParamValue) -> ConfigValue {
    match value {
        ParamValue::Enum(i) => ConfigValue::Enum(i),
        ParamValue::Number(n) => ConfigValue::Number(n),
        ParamValue::ByteSize(b) => ConfigValue::ByteSize(b),
        ParamValue::Bool(b) => ConfigValue::Bool(b),
    }
}

fn finish(output: Output, input: &InputSource, label: &str) -> Result<OutputMeta, CodecError> {
    let extension = match output.extension.trim() {
        "" => input.extension(),
        raw => {
            let ext = raw.strip_prefix('.').unwrap_or(raw).to_ascii_lowercase();
            if ext.is_empty() || ext.len() > MAX_EXTENSION || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(CodecError::Other(format!(
                    "{label} returned an invalid output extension {:?}",
                    clean_text(raw, 40)
                )));
            }
            ext
        }
    };
    let mut meta = OutputMeta::bytes(output.data, extension);
    meta.notes = output
        .notes
        .iter()
        .take(MAX_NOTES)
        .map(|note| clean_text(note, NOTE_LIMIT))
        .filter(|note| !note.is_empty())
        .collect();
    Ok(meta)
}

fn guest_error(label: &str, error: GuestError) -> CodecError {
    let message = |raw: String| match clean_text(&raw, MESSAGE_LIMIT) {
        m if m.is_empty() => format!("{label} reported an error without details"),
        m => m,
    };
    match error {
        GuestError::Unsupported(m) => CodecError::Unsupported(message(m)),
        GuestError::Corrupt(m) => CodecError::Corrupt(message(m)),
        GuestError::LimitExceeded(m) => CodecError::LimitExceeded(message(m)),
        GuestError::Cancelled => CodecError::Cancelled,
        GuestError::EngineUnavailable(m) => CodecError::EngineUnavailable(message(m)),
        GuestError::Tool(m) => CodecError::Tool(message(m)),
        GuestError::Io(m) => CodecError::Io(message(m)),
        GuestError::Other(m) => CodecError::Other(message(m)),
    }
}

/// Explains why a call did not return: our limits first (they are the cause even when the
/// guest noticed first), then the trap, then anything else.
pub(crate) fn call_failure(store: &Store<HostState>, limits: &CallLimits, error: wasmtime::Error) -> CodecError {
    let state = store.data();
    let label = &*state.call.plugin;
    tracing::debug!(plugin = label, "plugin call failed: {error:?}");
    let timeout = || {
        CodecError::LimitExceeded(format!(
            "{label} did not finish within its time limit of {} s",
            limits.timeout.as_secs_f64().ceil()
        ))
    };
    match state.call.interrupted {
        Some(Interruption::Cancelled) => return CodecError::Cancelled,
        Some(Interruption::Timeout) => return timeout(),
        None => {}
    }
    match state.limiter.hit {
        Some(LimitHit::Memory) => {
            return CodecError::LimitExceeded(format!(
                "{label} exceeded its memory limit of {}",
                format_si(limits.memory)
            ));
        }
        Some(LimitHit::Table) => {
            return CodecError::LimitExceeded(format!("{label} exceeded its function table limit"));
        }
        None => {}
    }
    let out_of_fuel = || {
        CodecError::LimitExceeded(format!(
            "{label} used up its CPU budget of {} instructions",
            format_count_grouped(limits.fuel)
        ))
    };
    let captured = state.call.output.text();
    let detail =
        if captured.is_empty() { String::new() } else { format!(": {}", clean_text(&captured, MESSAGE_LIMIT)) };
    if let Some(trap) = error.downcast_ref::<Trap>() {
        return match trap {
            Trap::OutOfFuel => out_of_fuel(),
            Trap::Interrupt => timeout(),
            Trap::StackOverflow => CodecError::LimitExceeded(format!("{label} exhausted its call stack{detail}")),
            trap => CodecError::Other(format!("{label} crashed ({trap}){detail}")),
        };
    }
    if let Some(exit) = error.downcast_ref::<wasmtime_wasi::I32Exit>() {
        return CodecError::Other(format!(
            "{label} exited with status {} instead of returning a result{detail}",
            exit.0
        ));
    }
    if store.get_fuel().is_ok_and(|fuel| fuel == 0) {
        return out_of_fuel();
    }
    let cause = clean_text(&error.root_cause().to_string(), MESSAGE_LIMIT);
    CodecError::Other(format!("{label} failed: {cause}{detail}"))
}

#[derive(Default)]
struct Sniffer {
    idle: Mutex<Vec<SniffInstance>>,
    failures: AtomicU32,
    disabled: AtomicBool,
}

struct SniffInstance {
    store: Store<HostState>,
    plugin: Instance,
    calls: u32,
}

impl Sniffer {
    fn sniff(&self, plugin: &LoadedPlugin, label: &Arc<str>, memory_cap: u64, header: &[u8]) -> u8 {
        if header.is_empty() || self.disabled.load(Ordering::Relaxed) {
            return 0;
        }
        let Ok(rt) = runtime::get() else { return 0 };
        let header = &header[..header.len().min(SNIFF_LEN)];
        let limits = CallLimits { memory: SNIFF_MEMORY.min(memory_cap), fuel: SNIFF_FUEL, timeout: SNIFF_TIMEOUT };
        let result = runtime::off_async_worker(|| {
            catch_unwind(AssertUnwindSafe(|| self.sniff_once(rt, plugin, label, &limits, header)))
                .unwrap_or_else(|panic| Err(host_panic(label, &*panic)))
        });
        match result {
            Ok(confidence) => {
                self.failures.store(0, Ordering::Relaxed);
                confidence
            }
            Err(error) => {
                self.failed(label, error);
                0
            }
        }
    }

    /// One `sniff` call on a pooled instance, or a new one when none is idle.
    fn sniff_once(
        &self,
        rt: &Runtime,
        plugin: &LoadedPlugin,
        label: &Arc<str>,
        limits: &CallLimits,
        header: &[u8],
    ) -> Result<u8, CodecError> {
        let pooled = self.idle.lock().unwrap_or_else(PoisonError::into_inner).pop();
        let _running = rt.begin_call();
        let mut instance = match pooled {
            Some(mut instance) => {
                runtime::arm(&mut instance.store, limits);
                instance
            }
            None => {
                let mut store = rt.new_store(Arc::clone(label), limits, None);
                match plugin.pre.instantiate(&mut store) {
                    Ok(plugin) => SniffInstance { store, plugin, calls: 0 },
                    Err(error) => return Err(call_failure(&store, limits, error)),
                }
            }
        };
        // A trapped instance cannot be entered again; on error it is dropped here.
        let confidence = instance
            .plugin
            .lighter_plugin_codec()
            .call_sniff(&mut instance.store, header)
            .map_err(|error| call_failure(&instance.store, limits, error))?;
        instance.calls += 1;
        if instance.calls < SNIFF_RECYCLE_AFTER {
            let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
            if idle.len() < SNIFF_MAX_IDLE {
                idle.push(instance);
            }
        }
        Ok(confidence)
    }

    fn failed(&self, label: &str, error: CodecError) {
        let failures = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        if failures >= SNIFF_MAX_FAILURES && !self.disabled.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                plugin = label,
                "format detection disabled for this run after {failures} consecutive failures; last: {error}"
            );
        } else {
            tracing::debug!(plugin = label, "format detection failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::ParamKind;

    const FLAG: ParamDef = ParamDef::new("drop_empty_lines", "DROP EMPTY LINES", ParamKind::Bool { default: true });

    #[test]
    fn config_entries_fill_defaults_and_skip_solver_keys() {
        let config = ResolvedConfig::new()
            .with("intensity", ParamValue::Enum(2))
            .with("__quality", ParamValue::Number(40.0))
            .with("misc_level", ParamValue::Number(3.0));
        let entries = config_entries(&config, &[FLAG]);
        let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["intensity", "max_size", "output", "metadata", "drop_empty_lines", "misc_level"]);
        assert!(matches!(entries[0].value, ConfigValue::Enum(2)));
        assert!(matches!(entries[1].value, ConfigValue::ByteSize(None)));
        assert!(matches!(entries[4].value, ConfigValue::Bool(true)));

        let off = config_entries(&ResolvedConfig::new().with("drop_empty_lines", ParamValue::Bool(false)), &[FLAG]);
        assert!(matches!(off[4].value, ConfigValue::Bool(false)));
    }

    #[test]
    fn output_extension_and_notes_are_sanitized() {
        let input = InputSource::from_bytes("data.JSONL", vec![1u8, 2], std::env::temp_dir());
        let out = |extension: &str| Output { data: vec![1], extension: extension.into(), notes: vec![] };
        assert_eq!(finish(out(""), &input, "plugin x").unwrap().extension, "jsonl");
        assert_eq!(finish(out(".NDJSON"), &input, "plugin x").unwrap().extension, "ndjson");
        for bad in ["../evil", "a/b", "x".repeat(17).as_str(), "c:", "."] {
            assert!(finish(out(bad), &input, "plugin x").is_err(), "{bad:?} accepted");
        }
        let noisy = Output {
            data: vec![],
            extension: String::new(),
            notes: (0..40).map(|i| format!("note\n{i}\u{1b}")).chain([String::new()]).collect(),
        };
        let meta = finish(noisy, &input, "plugin x").unwrap();
        assert_eq!(meta.notes.len(), MAX_NOTES);
        assert_eq!(meta.notes[3], "note 3");
    }

    #[test]
    fn guest_errors_keep_their_kind() {
        assert_eq!(
            guest_error("plugin x", GuestError::Corrupt("line 3: bad".into())),
            CodecError::Corrupt("line 3: bad".into())
        );
        assert_eq!(guest_error("plugin x", GuestError::Cancelled), CodecError::Cancelled);
        assert_eq!(
            guest_error("plugin x", GuestError::Other(" \n ".into())),
            CodecError::Other("plugin x reported an error without details".into())
        );
        assert_eq!(guest_error("plugin x", GuestError::Io("a\u{0}b".into())).kind(), "Io");
    }
}
