//! The process-wide Wasmtime engine, the sandboxed WASI host and per-call stores.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};
use std::{io, pin::Pin};

use lighter_plugin_sdk::ProgressSink;
use wasmtime::component::{HasData, HasSelf, Linker, Resource, ResourceTable};
use wasmtime::{Config, Engine, OptLevel, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline};
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};
use wasmtime_wasi::p2::bindings::clocks::monotonic_clock;
use wasmtime_wasi::p2::{DynPollable, OutputStream, Pollable, StreamResult};
use wasmtime_wasi::{HostWallClock, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use super::bindings;
use super::loader::LoadedPlugin;

/// How often the epoch advances while plugin code runs. Bounds the latency of timeouts and
/// cancellation; costs one host callback per tick per running call.
const EPOCH_TICK: Duration = Duration::from_millis(20);
/// Bytes of guest stdout/stderr kept per store, for error messages and debug logs.
const CAPTURE_LIMIT: usize = 16 * 1024;
/// Plugin log text kept per call.
const LOG_BUDGET: usize = 64 * 1024;
const LOG_LINE_LIMIT: usize = 1024;
/// Elements per table; Rust plugins use a few hundred.
const TABLE_ELEMENTS: usize = 1 << 20;

/// Runs `f` on a thread where wasmtime-wasi's synchronous shims may block on Tokio.
///
/// Those shims (`wasi:io` stream writes, `poll`, which a guest reaches through stdout, stderr or
/// `sleep`) `block_on` the current Tokio runtime, which panics on a thread that is driving async
/// tasks. So a call made from inside a Tokio runtime moves to a short-lived scoped thread, and
/// every call enters [`ambient`] so the shims never start wasmtime-wasi's own runtime, which
/// would spawn one worker thread per core.
pub(crate) fn off_async_worker<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    let mut f = Some(f);
    if tokio::runtime::Handle::try_current().is_ok() {
        let slot = &mut f;
        let joined = thread::scope(|scope| {
            thread::Builder::new()
                .name("lighter-wasm-call".into())
                .spawn_scoped(scope, move || with_ambient(slot.take().expect("closure present")))
                .map(|handle| handle.join())
        });
        match joined {
            Ok(Ok(value)) => return value,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            // No thread available: run here; a guest that reaches the shims then fails its call
            // through the caller's panic handling instead of hanging.
            Err(e) => tracing::debug!("cannot start a plugin call thread: {e}"),
        }
    }
    with_ambient(f.take().expect("closure not yet run"))
}

fn with_ambient<R>(f: impl FnOnce() -> R) -> R {
    let _entered = ambient().map(tokio::runtime::Runtime::enter);
    f()
}

/// One-worker Tokio runtime for the WASI shims, created on first use.
fn ambient() -> Option<&'static tokio::runtime::Runtime> {
    static AMBIENT: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
    AMBIENT
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(2)
                .thread_name("lighter-wasm-io")
                .enable_io()
                .enable_time()
                .build()
                .inspect_err(|e| tracing::warn!("cannot start the plugin I/O runtime: {e}"))
                .ok()
        })
        .as_ref()
}

/// Engine, linker and epoch ticker shared by every plugin in the process.
pub(crate) struct Runtime {
    pub engine: Engine,
    pub linker: Linker<HostState>,
    /// Hex digest of the engine's code-compatibility hash; part of every disk-cache key.
    pub compat: String,
    /// Plugins compiled in this process, by SHA-256 of their bytes.
    pub loaded: Mutex<std::collections::HashMap<[u8; 32], Arc<LoadedPlugin>>>,
    ticker: Ticker,
}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

/// The shared runtime, created on first use.
pub(crate) fn get() -> Result<&'static Runtime, String> {
    RUNTIME.get_or_init(Runtime::new).as_ref().map_err(Clone::clone)
}

impl Runtime {
    fn new() -> Result<Self, String> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.consume_fuel(true);
        config.epoch_interruption(true);
        config.cranelift_opt_level(OptLevel::Speed);
        let engine = Engine::new(&config)
            .map_err(|e| format!("the WebAssembly runtime is not available on this system: {e:#}"))?;

        let linker = build_linker(&engine).map_err(|e| format!("cannot set up the plugin host: {e:#}"))?;
        let ticker =
            Ticker::start(engine.clone()).map_err(|e| format!("cannot start the plugin timeout thread: {e}"))?;
        let compat = {
            use sha2::{Digest, Sha256};
            use std::hash::Hash;
            let mut hasher = Sha256Hasher(Sha256::new());
            engine.precompile_compatibility_hash().hash(&mut hasher);
            hex(&hasher.0.finalize()[..8])
        };
        Ok(Self { engine, linker, compat, loaded: Mutex::new(Default::default()), ticker })
    }

    /// Marks a call as running so the epoch ticker advances; the guard ends it.
    pub fn begin_call(&self) -> ActiveCall<'_> {
        self.ticker.begin()
    }

    /// A store for one call: WASI with no ambient authority, the memory limiter, fuel, and the
    /// wall-clock / cancellation check on every epoch tick.
    pub fn new_store(&self, plugin: Arc<str>, limits: &CallLimits, sink: Option<SinkRef>) -> Store<HostState> {
        let capture = CapturedOutput::default();
        let mut wasi = WasiCtxBuilder::new();
        wasi.stdout(capture.clone())
            .stderr(capture.clone())
            .wall_clock(FrozenWallClock)
            .allow_tcp(false)
            .allow_udp(false)
            .allow_ip_name_lookup(false);
        let state = HostState {
            wasi: wasi.build(),
            table: ResourceTable::new(),
            limiter: Limiter::new(limits.memory),
            clock_base: Instant::now(),
            call: CallState {
                plugin,
                deadline: Instant::now() + limits.timeout,
                sink,
                interrupted: None,
                output: capture,
                log_left: LOG_BUDGET,
            },
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limiter);
        store.epoch_deadline_callback(|mut ctx| {
            let call = &mut ctx.data_mut().call;
            if call.sink.is_some_and(|sink| sink.get().is_cancelled()) {
                call.interrupted = Some(Interruption::Cancelled);
                return Ok(UpdateDeadline::Interrupt);
            }
            if Instant::now() >= call.deadline {
                call.interrupted = Some(Interruption::Timeout);
                return Ok(UpdateDeadline::Interrupt);
            }
            Ok(UpdateDeadline::Continue(1))
        });
        arm(&mut store, limits);
        store
    }
}

/// Resets fuel, deadline and diagnostics before a call on a (possibly reused) store.
pub(crate) fn arm(store: &mut Store<HostState>, limits: &CallLimits) {
    // Fuel is enabled in `Runtime::new`, so this cannot fail.
    let _ = store.set_fuel(limits.fuel);
    store.set_epoch_deadline(1);
    store.data_mut().limiter.hit = None;
    let call = &mut store.data_mut().call;
    call.deadline = Instant::now() + limits.timeout;
    call.interrupted = None;
    call.log_left = LOG_BUDGET;
    call.output.clear();
}

fn build_linker(engine: &Engine) -> wasmtime::Result<Linker<HostState>> {
    let mut linker = Linker::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker)?;
    // Replace the monotonic clock so sleeping never blocks the host thread: epoch interruption
    // only fires inside WebAssembly, so a guest parked in a host-side sleep would outlive its
    // deadline. Sleeps return immediately; a guest that busy-waits instead burns its own fuel.
    linker.allow_shadowing(true);
    monotonic_clock::add_to_linker::<HostState, SandboxClock>(&mut linker, |state| SandboxClockView {
        table: &mut state.table,
        base: state.clock_base,
    })?;
    linker.allow_shadowing(false);
    bindings::CodecPlugin::add_to_linker::<HostState, HasSelf<HostState>>(&mut linker, |state| state)?;
    Ok(linker)
}

/// Limits for one call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CallLimits {
    pub memory: u64,
    pub fuel: u64,
    pub timeout: Duration,
}

/// Why the epoch callback stopped a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Interruption {
    Timeout,
    Cancelled,
}

/// Store data.
pub(crate) struct HostState {
    wasi: WasiCtx,
    table: ResourceTable,
    pub limiter: Limiter,
    clock_base: Instant,
    pub call: CallState,
}

pub(crate) struct CallState {
    /// Names the plugin in messages and logs (`plugin jsonl`).
    pub plugin: Arc<str>,
    pub deadline: Instant,
    pub sink: Option<SinkRef>,
    pub interrupted: Option<Interruption>,
    pub output: CapturedOutput,
    log_left: usize,
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

impl bindings::Host for HostState {
    fn progress(&mut self, percent: u8) {
        if let Some(sink) = self.call.sink {
            sink.get().progress(percent.min(100));
        }
    }

    fn log(&mut self, message: String) {
        if self.call.log_left == 0 {
            return;
        }
        let line = super::info::clean_text(&message, LOG_LINE_LIMIT.min(self.call.log_left));
        self.call.log_left = self.call.log_left.saturating_sub(line.len().max(1));
        if line.is_empty() {
            return;
        }
        tracing::debug!(plugin = &*self.call.plugin, "{line}");
        if let Some(sink) = self.call.sink {
            sink.get().log(&line);
        }
    }
}

/// A `&dyn ProgressSink` with its lifetime erased so it can live in store data, which Wasmtime
/// requires to be `'static`.
#[derive(Clone, Copy)]
pub(crate) struct SinkRef(NonNull<dyn ProgressSink + 'static>);

// SAFETY: `ProgressSink: Send + Sync`, so the pointee may be used from any thread; validity is
// the obligation `SinkRef::new` puts on its caller.
unsafe impl Send for SinkRef {}
// SAFETY: as above.
unsafe impl Sync for SinkRef {}

impl SinkRef {
    /// # Safety
    /// `sink` must outlive every use of the returned value, i.e. every store it is put in must
    /// be dropped (or never run again) before `sink` goes away.
    pub unsafe fn new(sink: &dyn ProgressSink) -> Self {
        let ptr: NonNull<dyn ProgressSink + '_> = NonNull::from(sink);
        // SAFETY: only the trait object's lifetime bound changes; layout is identical and the
        // caller guarantees the pointee outlives every use.
        Self(unsafe { std::mem::transmute::<NonNull<dyn ProgressSink + '_>, NonNull<dyn ProgressSink + 'static>>(ptr) })
    }

    pub fn get(&self) -> &dyn ProgressSink {
        // SAFETY: `SinkRef::new`'s contract keeps the pointee alive while any store holding this
        // value can run, and host callbacks only run while their store runs.
        unsafe { self.0.as_ref() }
    }
}

/// Which store limit refused a request during the current call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LimitHit {
    Memory,
    Table,
}

/// Caps the total linear memory of a store (across every memory of every core instance in the
/// component) and records that a cap refused growth, so a call that then fails is reported as a
/// limit rather than a crash. Refusals make `memory.grow` return -1 as WebAssembly specifies, so a
/// plugin that handles allocation failure can still return its own error.
pub(crate) struct Limiter {
    counts: StoreLimits,
    cap: usize,
    used: usize,
    /// The growth approved last, returned to the budget if the host then fails to provide it.
    approved: usize,
    pub hit: Option<LimitHit>,
}

impl Limiter {
    fn new(cap: u64) -> Self {
        let cap = usize::try_from(cap).unwrap_or(usize::MAX);
        let counts =
            StoreLimitsBuilder::new().table_elements(TABLE_ELEMENTS).instances(64).tables(64).memories(16).build();
        Self { counts, cap, used: 0, approved: 0, hit: None }
    }
}

impl ResourceLimiter for Limiter {
    fn memory_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> wasmtime::Result<bool> {
        if maximum.is_some_and(|max| desired > max) {
            // The memory's own declared maximum, not our cap.
            return Ok(false);
        }
        let growth = desired.saturating_sub(current);
        if self.used.saturating_add(growth) > self.cap {
            self.hit = Some(LimitHit::Memory);
            return Ok(false);
        }
        self.used += growth;
        self.approved = growth;
        Ok(true)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        // The host could not map memory the cap allowed; the guest sees -1 like any refusal.
        tracing::debug!("plugin memory growth failed on the host: {error:#}");
        self.used -= std::mem::take(&mut self.approved);
        self.hit = Some(LimitHit::Memory);
        Ok(())
    }

    fn table_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> wasmtime::Result<bool> {
        let allowed = self.counts.table_growing(current, desired, maximum)?;
        if desired > TABLE_ELEMENTS {
            self.hit = Some(LimitHit::Table);
        }
        Ok(allowed)
    }

    fn instances(&self) -> usize {
        self.counts.instances()
    }

    fn tables(&self) -> usize {
        self.counts.tables()
    }

    fn memories(&self) -> usize {
        self.counts.memories()
    }
}

/// Keeps the epoch advancing only while plugin code runs, so an idle process has no timer
/// wake-ups.
struct Ticker {
    thread: Thread,
    active: Arc<AtomicUsize>,
}

impl Ticker {
    fn start(engine: Engine) -> io::Result<Self> {
        let active = Arc::new(AtomicUsize::new(0));
        let running = Arc::clone(&active);
        let handle = thread::Builder::new().name("lighter-wasm-epoch".into()).spawn(move || {
            loop {
                if running.load(Ordering::Acquire) == 0 {
                    thread::park();
                    continue;
                }
                thread::sleep(EPOCH_TICK);
                engine.increment_epoch();
            }
        })?;
        Ok(Self { thread: handle.thread().clone(), active })
    }

    fn begin(&self) -> ActiveCall<'_> {
        if self.active.fetch_add(1, Ordering::AcqRel) == 0 {
            self.thread.unpark();
        }
        ActiveCall(self)
    }
}

pub(crate) struct ActiveCall<'a>(&'a Ticker);

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Wall clock frozen at the Unix epoch: plugins get no real time of day.
struct FrozenWallClock;

impl HostWallClock for FrozenWallClock {
    fn resolution(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn now(&self) -> Duration {
        Duration::ZERO
    }
}

/// `wasi:clocks/monotonic-clock` whose timers are always already expired.
struct SandboxClock;

impl HasData for SandboxClock {
    type Data<'a> = SandboxClockView<'a>;
}

struct SandboxClockView<'a> {
    table: &'a mut ResourceTable,
    base: Instant,
}

impl SandboxClockView<'_> {
    fn expired(&mut self) -> wasmtime::Result<Resource<DynPollable>> {
        let timer = self.table.push(Expired)?;
        wasmtime_wasi::p2::subscribe(self.table, timer)
    }
}

impl monotonic_clock::Host for SandboxClockView<'_> {
    fn now(&mut self) -> wasmtime::Result<monotonic_clock::Instant> {
        Ok(u64::try_from(self.base.elapsed().as_nanos()).unwrap_or(u64::MAX))
    }

    fn resolution(&mut self) -> wasmtime::Result<monotonic_clock::Duration> {
        Ok(1)
    }

    fn subscribe_instant(&mut self, _when: monotonic_clock::Instant) -> wasmtime::Result<Resource<DynPollable>> {
        self.expired()
    }

    fn subscribe_duration(&mut self, _when: monotonic_clock::Duration) -> wasmtime::Result<Resource<DynPollable>> {
        self.expired()
    }
}

struct Expired;

#[wasmtime_wasi::async_trait]
impl Pollable for Expired {
    async fn ready(&mut self) {}
}

/// Guest stdout/stderr: keeps the first [`CAPTURE_LIMIT`] bytes and accepts (and drops) the
/// rest, so a chatty plugin never fails on a write.
#[derive(Clone, Default)]
pub(crate) struct CapturedOutput(Arc<Mutex<Vec<u8>>>);

impl CapturedOutput {
    fn append(&self, bytes: &[u8]) {
        let mut buf = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let room = CAPTURE_LIMIT.saturating_sub(buf.len());
        buf.extend_from_slice(&bytes[..bytes.len().min(room)]);
    }

    fn clear(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }

    /// Captured text with Rust's backtrace hint removed and whitespace collapsed.
    pub fn text(&self) -> String {
        let buf = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let text = String::from_utf8_lossy(&buf);
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("note: run with `RUST_BACKTRACE"))
            .collect();
        lines.join(" ")
    }
}

impl IsTerminal for CapturedOutput {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for CapturedOutput {
    fn p2_stream(&self) -> Box<dyn OutputStream> {
        Box::new(self.clone())
    }

    fn async_stream(&self) -> Box<dyn tokio::io::AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }
}

impl OutputStream for CapturedOutput {
    fn write(&mut self, bytes: bytes::Bytes) -> StreamResult<()> {
        self.append(&bytes);
        Ok(())
    }

    fn flush(&mut self) -> StreamResult<()> {
        Ok(())
    }

    fn check_write(&mut self) -> StreamResult<usize> {
        Ok(1024 * 1024)
    }
}

#[wasmtime_wasi::async_trait]
impl Pollable for CapturedOutput {
    async fn ready(&mut self) {}
}

impl tokio::io::AsyncWrite for CapturedOutput {
    fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.append(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// `std::hash::Hasher` over SHA-256, for hashing Wasmtime's compatibility key stably.
struct Sha256Hasher(sha2::Sha256);

impl std::hash::Hasher for Sha256Hasher {
    fn finish(&self) -> u64 {
        // Only `write` is used; the digest is read from the inner hasher.
        0
    }

    fn write(&mut self, bytes: &[u8]) {
        sha2::Digest::update(&mut self.0, bytes);
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 64 * 1024;

    #[test]
    fn limiter_caps_total_memory_and_records_refusals() {
        let mut limiter = Limiter::new(4 * PAGE as u64);
        assert!(limiter.memory_growing(0, 2 * PAGE, None).unwrap());
        // A second memory draws on the same budget.
        assert!(limiter.memory_growing(0, 2 * PAGE, None).unwrap());
        assert_eq!(limiter.hit, None);
        assert!(!limiter.memory_growing(2 * PAGE, 3 * PAGE, None).unwrap());
        assert_eq!(limiter.hit, Some(LimitHit::Memory));

        // A memory's own declared maximum is not our cap.
        let mut limiter = Limiter::new(1 << 30);
        assert!(!limiter.memory_growing(0, 2 * PAGE, Some(PAGE)).unwrap());
        assert_eq!(limiter.hit, None);

        // Growth the host fails to provide goes back to the budget.
        assert!(limiter.memory_growing(0, PAGE, None).unwrap());
        limiter.memory_grow_failed(wasmtime::Error::msg("out of address space")).unwrap();
        assert_eq!((limiter.used, limiter.hit), (0, Some(LimitHit::Memory)));

        let mut limiter = Limiter::new(1 << 30);
        assert!(limiter.table_growing(0, 1024, None).unwrap());
        assert!(!limiter.table_growing(1024, TABLE_ELEMENTS + 1, None).unwrap());
        assert_eq!(limiter.hit, Some(LimitHit::Table));
    }

    #[test]
    fn calls_leave_async_threads_and_keep_panics() {
        let outside = thread::current().id();
        assert_eq!(off_async_worker(|| thread::current().id()), outside);
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let inside = runtime.block_on(async { off_async_worker(|| thread::current().id()) });
        assert_ne!(inside, outside);
        let panic = std::panic::catch_unwind(|| off_async_worker(|| panic!("from the call")));
        assert!(panic.is_err());
        let panic =
            runtime.block_on(async { std::panic::catch_unwind(|| off_async_worker(|| panic!("from the call"))) });
        assert!(panic.is_err());
    }
}
