//! [`WorkerPool`]: sandboxed `lighter-worker[-gpl]` processes reused across files.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use lighter_plugin_sdk::{
    CodecError, InputSource, OutputData, OutputMeta, Preview, ProgressSink, ResolvedConfig, SandboxHost,
};

use super::process::{Exit, Process, ProcessRef, Role, SpawnSpec, Spawned, spawn};
use super::watchdog::{Watchdog, guarded};
use super::{SandboxLimits, WORKER_IDLE_EXIT, WORKER_MAX_JOBS, format_limit};
use crate::tools::{ToolLocator, WORKER_DIR_ENV, worker_name};
use crate::worker_protocol::{
    Direction, FrameKind, FrameReader, MAX_CHUNK_LEN, OutputHeader, PROTOCOL_VERSION, ProtocolError, Ready, Request,
    WorkerMessage, parse_worker, write_frame, write_request,
};

/// Idle workers are reused only well before they exit on their own ([`WORKER_IDLE_EXIT`]).
const REUSE_WITHIN: Duration = WORKER_IDLE_EXIT.saturating_sub(Duration::from_millis(500));
/// First start can be slow while antivirus software scans the executable.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_WAIT: Duration = Duration::from_secs(2);
const ACQUIRE_POLL: Duration = Duration::from_millis(50);
const STDERR_TAIL: usize = 8 * 1024;
const STDIN_BUFFER: usize = 64 * 1024;
/// Backstop for a worker that outlives the parent (Unix `RLIMIT_CPU`): a day of every core.
const WORKER_CPU_HOURS: u64 = 24;

/// Pooled worker processes, at most `max_workers_per_host` per worker executable.
///
/// [`WorkerPool::run`] is called concurrently from the scheduler's threads; each call checks out
/// one worker, streams the file to it, and returns the worker to the pool unless the job failed
/// or the worker reached [`WORKER_MAX_JOBS`].
///
/// A worker is started for one thread budget (the job's `__threads`): some engines size a
/// process-wide thread pool once, so a worker only takes jobs with the budget it started with.
/// When every slot is taken, an idle worker with another budget is retired to make room.
pub struct WorkerPool {
    locator: Arc<ToolLocator>,
    max_per_host: usize,
    state: Mutex<PoolState>,
    released: Condvar,
}

#[derive(Default)]
struct PoolState {
    shut_down: bool,
    /// Indexed by [`slot_index`].
    hosts: [Slots; 2],
    next_id: u64,
    /// Workers currently serving a job, so [`WorkerPool::shutdown`] can kill them.
    busy: HashMap<u64, ProcessRef>,
}

#[derive(Default)]
struct Slots {
    /// Most recently used last.
    idle: Vec<Worker>,
    /// Idle, busy and starting workers.
    live: usize,
}

struct Worker {
    id: u64,
    name: &'static str,
    process: Process,
    process_ref: ProcessRef,
    stdin: BufWriter<File>,
    stdout: FrameReader<File>,
    stderr: Arc<StderrTail>,
    jobs: u32,
    idle_since: Instant,
    /// The thread budget its engines' process-wide pools were sized for.
    threads: usize,
}

/// Why a job did not produce output.
enum Failure {
    /// The worker reported an error for this file.
    Codec(CodecError),
    /// The worker sent something the protocol does not allow.
    Protocol(ProtocolError),
    /// The pipes closed or failed: the worker died or was killed.
    Died { responded: bool },
    /// The core could not read the input file.
    Input(CodecError),
}

/// How a job ended when it produced no output.
enum Served {
    /// The worker exited cleanly before reading the request (see [`WorkerPool::run`]).
    Stale,
    /// The engine reported `AlreadyOptimal`; the worker is healthy and stays.
    Optimal(CodecError),
    Failed(CodecError),
}

/// A slot counted in `live` for a worker that is still starting; dropping it frees the slot.
struct Reservation<'a> {
    pool: &'a WorkerPool,
    slot: usize,
}

impl<'a> Reservation<'a> {
    /// Hands the slot to a started worker, which must already be registered in `busy`.
    fn into_lease(self, worker: Worker) -> Lease<'a> {
        let reservation = std::mem::ManuallyDrop::new(self);
        Lease { pool: reservation.pool, slot: reservation.slot, worker: Some(worker) }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.pool.lock().hosts[self.slot].live -= 1;
        self.pool.released.notify_one();
    }
}

/// A checked-out worker. Dropping the lease, also while unwinding from a panicking sink, retires
/// the worker and frees its slot; [`Lease::finish`] may return it to the pool instead.
struct Lease<'a> {
    pool: &'a WorkerPool,
    slot: usize,
    worker: Option<Worker>,
}

impl Lease<'_> {
    fn worker(&mut self) -> &mut Worker {
        self.worker.as_mut().expect("a lease holds its worker until it ends")
    }

    fn finish(mut self, reusable: bool) {
        if let Some(worker) = self.worker.take() {
            self.pool.release(self.slot, worker, reusable);
        }
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.pool.release(self.slot, worker, false);
        }
    }
}

impl WorkerPool {
    /// `max_workers_per_host` is capped at the size of the Rayon pool, which is the most jobs that
    /// can ask for a worker at once.
    pub fn new(locator: Arc<ToolLocator>, max_workers_per_host: usize) -> Self {
        let max_per_host = max_workers_per_host.clamp(1, rayon::current_num_threads().max(1));
        Self { locator, max_per_host, state: Mutex::new(PoolState::default()), released: Condvar::new() }
    }

    /// Compresses `input` with `codec_id` in a worker of `host` (`Worker` or `WorkerGpl`).
    pub fn run(
        &self,
        host: SandboxHost,
        codec_id: &str,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
        limits: &SandboxLimits,
    ) -> Result<OutputMeta, CodecError> {
        let Some(slot) = slot_index(host) else {
            return Err(CodecError::Other(format!("{codec_id} runs {host:?}, not in a sandboxed worker")));
        };
        if limits.memory_bytes > 0 && input.len() > limits.memory_bytes {
            return Err(CodecError::LimitExceeded(format!(
                "{} is larger than the {} memory limit for this format",
                input.name(),
                format_limit(limits.memory_bytes)
            )));
        }
        let request = Request::new(codec_id, input.name(), input.len(), config);
        let threads = config.thread_budget();
        let mut retried = false;
        loop {
            if sink.is_cancelled() {
                return Err(CodecError::Cancelled);
            }
            let mut lease = match self.checkout(slot, host, sink, limits.memory_bytes, threads) {
                Ok(lease) => lease,
                Err(error) => return Err(if self.lock().shut_down { CodecError::Cancelled } else { error }),
            };
            let worker = lease.worker();
            let reused = worker.jobs > 0;
            match serve(worker, &request, input, sink, limits) {
                Ok(output) => {
                    worker.jobs += 1;
                    let reusable = worker.jobs < WORKER_MAX_JOBS;
                    lease.finish(reusable);
                    return Ok(output);
                }
                // The engine found nothing to gain and the worker keeps serving (see `run_job`),
                // so a folder of already optimized files does not start a worker per file.
                Err(Served::Optimal(error)) => {
                    worker.jobs += 1;
                    let reusable = worker.jobs < WORKER_MAX_JOBS;
                    lease.finish(reusable);
                    return Err(error);
                }
                // A reused worker that exits cleanly without answering hit its idle exit just as
                // the request arrived; the file never reached an engine, so try once more.
                Err(Served::Stale) if reused && !retried => {
                    tracing::debug!(worker = worker.name, "idle worker exited before the request; retrying");
                    retried = true;
                }
                Err(Served::Stale) => {
                    return Err(CodecError::Other(format!("{} exited before answering", worker.name)));
                }
                Err(Served::Failed(error)) => {
                    drop(lease);
                    // Workers killed by `shutdown` look like crashes from here.
                    return Err(if self.lock().shut_down { CodecError::Cancelled } else { error });
                }
            }
        }
    }

    /// Kills every worker, busy ones included; their `run` calls return `Cancelled`. Later calls
    /// to `run` fail with `Cancelled` too.
    pub fn shutdown(&self) {
        let idle: Vec<Worker> = {
            let mut state = self.lock();
            state.shut_down = true;
            for process in state.busy.values() {
                process.kill();
            }
            let mut idle = Vec::new();
            for slots in &mut state.hosts {
                slots.live -= slots.idle.len();
                idle.append(&mut slots.idle);
            }
            idle
        };
        self.released.notify_all();
        drop(idle);
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn checkout(
        &self,
        slot: usize,
        host: SandboxHost,
        sink: &dyn ProgressSink,
        memory: u64,
        threads: usize,
    ) -> Result<Lease<'_>, CodecError> {
        loop {
            let mut retired = Vec::new();
            let next = {
                let mut state = self.lock();
                if state.shut_down {
                    return Err(CodecError::Cancelled);
                }
                let state = &mut *state;
                let slots = &mut state.hosts[slot];
                for mut worker in std::mem::take(&mut slots.idle) {
                    if worker.idle_since.elapsed() < REUSE_WITHIN && matches!(worker.process.try_wait(), Ok(None)) {
                        slots.idle.push(worker);
                    } else {
                        slots.live -= 1;
                        retired.push(worker);
                    }
                }
                let mut reused = None;
                // Most recently used first, among workers sized for this budget.
                while let Some(index) = slots.idle.iter().rposition(|w| w.threads == threads) {
                    let mut worker = slots.idle.remove(index);
                    // Linux can only lower a running worker's address-space cap.
                    if worker.process.set_memory_limit(memory) {
                        reused = Some(worker);
                        break;
                    }
                    slots.live -= 1;
                    retired.push(worker);
                }
                if reused.is_none() && slots.live >= self.max_per_host && !slots.idle.is_empty() {
                    // Every slot is taken and none fits: the least recently used idle worker
                    // makes room for one with this budget.
                    slots.live -= 1;
                    retired.push(slots.idle.remove(0));
                }
                if let Some(worker) = reused {
                    state.busy.insert(worker.id, worker.process_ref);
                    Some(Ok(worker))
                } else if slots.live < self.max_per_host {
                    slots.live += 1;
                    state.next_id += 1;
                    Some(Err(state.next_id))
                } else {
                    None
                }
            };
            drop(retired);
            match next {
                Some(Ok(worker)) => return Ok(Lease { pool: self, slot, worker: Some(worker) }),
                Some(Err(id)) => return self.start(Reservation { pool: self, slot }, id, host, sink, memory, threads),
                None => {
                    let state = self.lock();
                    if !state.shut_down {
                        drop(self.released.wait_timeout(state, ACQUIRE_POLL));
                    }
                    if sink.is_cancelled() {
                        return Err(CodecError::Cancelled);
                    }
                }
            }
        }
    }

    /// Starts worker `id` in the slot `reservation` holds.
    fn start<'a>(
        &'a self,
        reservation: Reservation<'a>,
        id: u64,
        host: SandboxHost,
        sink: &dyn ProgressSink,
        memory: u64,
        threads: usize,
    ) -> Result<Lease<'a>, CodecError> {
        let worker = launch_worker(&self.locator, id, host, memory, threads)?;
        {
            let mut state = self.lock();
            if state.shut_down {
                return Err(CodecError::Cancelled);
            }
            // Registered before the handshake so `shutdown` can stop a worker that hangs there.
            state.busy.insert(id, worker.process_ref);
        }
        let mut lease = reservation.into_lease(worker);
        handshake(lease.worker(), sink)?;
        Ok(lease)
    }

    /// Returns a checked-out worker; it goes back to the idle list only when `reusable`.
    fn release(&self, slot: usize, mut worker: Worker, reusable: bool) {
        let retired = {
            let mut state = self.lock();
            state.busy.remove(&worker.id);
            if reusable && !state.shut_down {
                worker.idle_since = Instant::now();
                state.hosts[slot].idle.push(worker);
                None
            } else {
                state.hosts[slot].live -= 1;
                Some(worker)
            }
        };
        self.released.notify_one();
        drop(retired);
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for WorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.lock();
        f.debug_struct("WorkerPool")
            .field("max_per_host", &self.max_per_host)
            .field("live", &[state.hosts[0].live, state.hosts[1].live])
            .field("busy", &state.busy.len())
            .finish()
    }
}

fn slot_index(host: SandboxHost) -> Option<usize> {
    match host {
        SandboxHost::Worker => Some(0),
        SandboxHost::WorkerGpl => Some(1),
        SandboxHost::InProcess | SandboxHost::ExternalTool => None,
    }
}

/// One job on a checked-out worker.
fn serve(
    worker: &mut Worker,
    request: &Request,
    input: &InputSource,
    sink: &dyn ProgressSink,
    limits: &SandboxLimits,
) -> Result<OutputMeta, Served> {
    // Discard memory events from earlier jobs; the cap may have changed since.
    worker.process_ref.job_events(false);
    worker.stderr.clear();
    let watchdog = Watchdog::new(sink, limits.wall_timeout, limits.stall_timeout)
        .with_memory(limits.memory_bytes, cfg!(target_os = "macos"));
    let process_ref = worker.process_ref;
    let result = guarded(&watchdog, process_ref, || exchange(worker, request, input, sink, limits, &watchdog))
        .map_err(|e| Served::Failed(CodecError::Other(format!("could not watch {}: {e}", worker.name))))?;
    let what = format!("the {} engine", request.codec);
    match result {
        Ok(output) => Ok(output),
        // The watchdog may have killed the worker while it was reporting.
        Err(Failure::Codec(error)) => match watchdog.fired() {
            Some(fired) => Err(Served::Failed(fired.error(&what))),
            None if matches!(error, CodecError::AlreadyOptimal(_)) => Err(Served::Optimal(error)),
            None => Err(Served::Failed(error)),
        },
        Err(Failure::Input(error)) => {
            worker.process.kill();
            Err(Served::Failed(error))
        }
        Err(Failure::Protocol(error)) => {
            worker.process.kill();
            match watchdog.fired() {
                Some(fired) => Err(Served::Failed(fired.error(&what))),
                None => {
                    tracing::warn!(worker = worker.name, %error, "worker broke the protocol");
                    Err(Served::Failed(CodecError::Other(format!("{} sent an invalid reply ({error})", worker.name))))
                }
            }
        }
        Err(Failure::Died { responded }) => {
            let exit = wait_or_kill(&mut worker.process);
            if let Some(fired) = watchdog.check_memory(process_ref) {
                return Err(Served::Failed(fired.error(&what)));
            }
            let reused = worker.jobs > 0;
            if !responded && reused && exit == Some(Exit::Code(0)) {
                return Err(Served::Stale);
            }
            worker.stderr.wait_closed(EXIT_WAIT);
            let tail = worker.stderr.text();
            if exit.is_some_and(Exit::is_abort) && mentions_out_of_memory(&tail) {
                return Err(Served::Failed(super::watchdog::Fired::Memory(limits.memory_bytes).error(&what)));
            }
            let exit = exit.map_or_else(|| "did not exit".to_owned(), |e| e.to_string());
            let detail = last_line(&tail).map(|line| format!("; last message: {line}")).unwrap_or_default();
            Err(Served::Failed(CodecError::Other(format!("{what} crashed in {} ({exit}){detail}", worker.name))))
        }
    }
}

fn exchange(
    worker: &mut Worker,
    request: &Request,
    input: &InputSource,
    sink: &dyn ProgressSink,
    limits: &SandboxLimits,
    watchdog: &Watchdog<'_>,
) -> Result<OutputMeta, Failure> {
    if let Err(failure) = send(&mut worker.stdin, request, input, watchdog) {
        // A worker that rejected the request may have said why before closing its input.
        if let Failure::Input(_) = failure {
            return Err(failure);
        }
    }
    receive(&mut worker.stdout, sink, limits, watchdog)
}

fn send(
    stdin: &mut BufWriter<File>,
    request: &Request,
    input: &InputSource,
    watchdog: &Watchdog<'_>,
) -> Result<(), Failure> {
    let pipe = |_: io::Error| Failure::Died { responded: false };
    write_request(stdin, request).map_err(pipe)?;
    if let Some(bytes) = input.bytes() {
        for chunk in bytes.chunks(MAX_CHUNK_LEN) {
            write_frame(stdin, FrameKind::InputChunk, &[chunk]).map_err(pipe)?;
            watchdog.touch();
        }
    } else if let Some(path) = input.path() {
        let unreadable = |e: io::Error| {
            let detail = match e.kind() {
                io::ErrorKind::UnexpectedEof => "it got shorter while it was being read".to_owned(),
                _ => e.to_string(),
            };
            Failure::Input(CodecError::Io(format!("cannot read {}: {detail}", path.display())))
        };
        let mut file = File::open(path).map_err(unreadable)?;
        let mut remaining = input.len();
        let mut buf = vec![0u8; MAX_CHUNK_LEN.min(usize::try_from(remaining).unwrap_or(MAX_CHUNK_LEN))];
        while remaining > 0 {
            let len = buf.len().min(usize::try_from(remaining).unwrap_or(usize::MAX));
            file.read_exact(&mut buf[..len]).map_err(unreadable)?;
            write_frame(stdin, FrameKind::InputChunk, &[&buf[..len]]).map_err(pipe)?;
            remaining -= len as u64;
            watchdog.touch();
        }
    }
    write_frame(stdin, FrameKind::InputEnd, &[]).map_err(pipe)?;
    stdin.flush().map_err(pipe)
}

fn receive(
    stdout: &mut FrameReader<File>,
    sink: &dyn ProgressSink,
    limits: &SandboxLimits,
    watchdog: &Watchdog<'_>,
) -> Result<OutputMeta, Failure> {
    let mut responded = false;
    let read_failed = |error: ProtocolError, responded: bool| match error {
        ProtocolError::Io(_) | ProtocolError::Truncated => Failure::Died { responded },
        other => Failure::Protocol(other),
    };
    let mut announced: Option<OutputHeader> = None;
    let mut data: Vec<u8> = Vec::new();
    loop {
        let header = match stdout.read_header(Direction::ToCore) {
            Ok(Some(header)) => header,
            Ok(None) => return Err(Failure::Died { responded }),
            Err(error) => return Err(read_failed(error, responded)),
        };
        responded = true;
        watchdog.touch();
        if header.kind == FrameKind::OutputChunk {
            let Some(meta) = &announced else {
                return Err(Failure::Protocol(ProtocolError::Unexpected(header.kind, "output before OutputMeta")));
            };
            if (data.len() + header.len) as u64 > meta.len {
                return Err(Failure::Protocol(ProtocolError::Unexpected(header.kind, "more output than announced")));
            }
            stdout.append_payload(header, &mut data).map_err(|e| read_failed(e, true))?;
            continue;
        }
        let payload = stdout.read_payload(header).map_err(|e| read_failed(e, true))?;
        match parse_worker(header.kind, payload).map_err(Failure::Protocol)? {
            WorkerMessage::Progress(percent) => {
                if announced.is_none() {
                    sink.progress(percent);
                }
            }
            WorkerMessage::Preview { width, height, rgba } => {
                sink.preview(Preview::Rgba { width: u32::from(width), height: u32::from(height), pixels: rgba });
            }
            WorkerMessage::Waveform(peaks) => sink.preview(Preview::Waveform { peaks }),
            WorkerMessage::PageAspect { width_pt, height_pt, pages } => {
                sink.preview(Preview::PageAspect { width_pt, height_pt, pages });
            }
            WorkerMessage::Log(message) => sink.log(message),
            WorkerMessage::OutputMeta(meta) => {
                if announced.is_some() {
                    return Err(Failure::Protocol(ProtocolError::Unexpected(header.kind, "a second OutputMeta")));
                }
                let too_big = || {
                    Failure::Codec(CodecError::LimitExceeded(format!(
                        "the compressed file ({} bytes) does not fit the {} memory limit",
                        meta.len,
                        format_limit(limits.memory_bytes)
                    )))
                };
                if limits.memory_bytes > 0 && meta.len > limits.memory_bytes {
                    return Err(too_big());
                }
                let len = usize::try_from(meta.len).map_err(|_| too_big())?;
                data.try_reserve_exact(len).map_err(|_| too_big())?;
                announced = Some(meta);
            }
            WorkerMessage::OutputEnd => {
                let Some(meta) = announced.take() else {
                    return Err(Failure::Protocol(ProtocolError::Unexpected(
                        header.kind,
                        "OutputEnd before OutputMeta",
                    )));
                };
                if data.len() as u64 != meta.len {
                    return Err(Failure::Protocol(ProtocolError::Unexpected(
                        header.kind,
                        "less output than announced",
                    )));
                }
                return Ok(meta.into_meta(OutputData::Bytes(data)));
            }
            WorkerMessage::Error(error) => return Err(Failure::Codec(error)),
            WorkerMessage::Ready(_) | WorkerMessage::OutputChunk(_) => {
                return Err(Failure::Protocol(ProtocolError::Unexpected(header.kind, "during a job")));
            }
        }
    }
}

fn launch_worker(
    locator: &ToolLocator,
    id: u64,
    host: SandboxHost,
    memory: u64,
    threads: usize,
) -> Result<Worker, CodecError> {
    let name = worker_name(host).unwrap_or("lighter-worker");
    let program = locator.worker(host).ok_or_else(|| {
        CodecError::EngineUnavailable(format!(
            "{name} is missing from this installation; reinstall Lighter or set {WORKER_DIR_ENV} to the folder that \
             contains it"
        ))
    })?;
    let args = [OsString::from("--max-jobs"), OsString::from(WORKER_MAX_JOBS.to_string())];
    let cores = thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let spec = SpawnSpec {
        program: &program,
        args: &args,
        role: Role::Worker,
        memory_limit: memory,
        cpu_limit: Duration::from_secs(WORKER_CPU_HOURS * 3600 * cores),
        read_paths: &[],
        write_dirs: &[],
        cwd: program.parent(),
        pipe_stdin: true,
        threads,
    };
    let Spawned { process, stdin, stdout, stderr } = spawn(&spec)
        .map_err(|e| CodecError::EngineUnavailable(format!("could not start {name} ({}): {e}", program.display())))?;
    let stdin = stdin.ok_or_else(|| CodecError::Other(format!("{name} started without an input pipe")))?;
    let stderr = Arc::new(stderr);
    let process_ref = process.process_ref(&[&stdout, &*stderr]);
    let tail = StderrTail::spawn(name, process.pid(), Arc::clone(&stderr))
        .map_err(|e| CodecError::Other(format!("could not watch {name}: {e}")))?;
    Ok(Worker {
        id,
        name,
        process,
        process_ref,
        stdin: BufWriter::with_capacity(STDIN_BUFFER, stdin),
        stdout: FrameReader::new(stdout),
        stderr: tail,
        jobs: 0,
        idle_since: Instant::now(),
        threads,
    })
}

/// Waits for the worker's `Ready` frame, which it sends once its sandbox is in place.
fn handshake(worker: &mut Worker, sink: &dyn ProgressSink) -> Result<(), CodecError> {
    let name = worker.name;
    let watchdog = Watchdog::new(sink, Some(HANDSHAKE_TIMEOUT), HANDSHAKE_TIMEOUT);
    let ready = guarded(&watchdog, worker.process_ref, || read_ready(&mut worker.stdout))
        .map_err(|e| CodecError::Other(format!("could not watch {name}: {e}")))?;
    match ready {
        Ok(ready) if ready.protocol == PROTOCOL_VERSION => {
            tracing::debug!(worker = name, pid = ready.pid, sandbox = ?ready.sandbox, "worker ready");
            Ok(())
        }
        Ok(ready) => Err(CodecError::Other(format!(
            "{name} speaks worker protocol {} but this Lighter needs {PROTOCOL_VERSION}; reinstall Lighter",
            ready.protocol
        ))),
        Err(Handshake::Refused(error)) => {
            Err(CodecError::Other(format!("{name} could not enter its sandbox: {}", error.message())))
        }
        Err(Handshake::Invalid(error)) => Err(CodecError::Other(format!("{name} sent an invalid greeting ({error})"))),
        Err(Handshake::Closed) => {
            if let Some(fired) = watchdog.fired() {
                return Err(match fired {
                    super::watchdog::Fired::Cancelled => CodecError::Cancelled,
                    _ => CodecError::Other(format!("{name} did not start within {} s", HANDSHAKE_TIMEOUT.as_secs())),
                });
            }
            let exit = wait_or_kill(&mut worker.process);
            worker.stderr.wait_closed(EXIT_WAIT);
            let exit = exit.map_or_else(|| "did not exit".to_owned(), |e| e.to_string());
            let detail = last_line(&worker.stderr.text()).map(|l| format!("; last message: {l}")).unwrap_or_default();
            Err(CodecError::Other(format!("{name} exited during startup ({exit}){detail}")))
        }
    }
}

enum Handshake {
    Closed,
    Refused(CodecError),
    Invalid(ProtocolError),
}

fn read_ready(stdout: &mut FrameReader<File>) -> Result<Ready, Handshake> {
    match stdout.next_worker() {
        Ok(Some(WorkerMessage::Ready(ready))) => Ok(ready),
        Ok(Some(WorkerMessage::Error(error))) => Err(Handshake::Refused(error)),
        Ok(Some(_)) => Err(Handshake::Invalid(ProtocolError::Unexpected(FrameKind::Ready, "expected Ready first"))),
        Ok(None) | Err(ProtocolError::Io(_) | ProtocolError::Truncated) => Err(Handshake::Closed),
        Err(error) => Err(Handshake::Invalid(error)),
    }
}

fn wait_or_kill(process: &mut Process) -> Option<Exit> {
    if let Ok(Some(exit)) = process.wait_timeout(EXIT_WAIT) {
        return Some(exit);
    }
    process.kill();
    process.wait_timeout(EXIT_WAIT).ok().flatten()
}

/// Allocation failures as the Rust and C++ runtimes report them before aborting.
fn mentions_out_of_memory(stderr: &str) -> bool {
    ["memory allocation of", "bad_alloc", "out of memory"].iter().any(|needle| stderr.contains(needle))
}

fn last_line(text: &str) -> Option<String> {
    const MAX_CHARS: usize = 300;
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    Some(match line.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    })
}

/// The end of a worker's stderr, read by a thread for the worker's whole life. Engines print
/// diagnostics there; the core logs them at debug level and quotes the last line in crash reports.
#[derive(Default)]
struct StderrTail {
    state: Mutex<TailState>,
}

#[derive(Default)]
struct TailState {
    bytes: Vec<u8>,
    closed: bool,
}

impl StderrTail {
    fn spawn(name: &'static str, pid: u32, pipe: Arc<File>) -> io::Result<Arc<Self>> {
        let tail = Arc::new(Self::default());
        let writer = Arc::clone(&tail);
        thread::Builder::new().name(format!("{name}-{pid}-stderr")).spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match (&*pipe).read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&buf[..n]);
                        for line in text.lines().filter(|l| !l.trim().is_empty()) {
                            tracing::debug!(worker = name, pid, "{line}");
                        }
                        writer.append(&buf[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            writer.lock().closed = true;
        })?;
        Ok(tail)
    }

    fn lock(&self) -> MutexGuard<'_, TailState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn append(&self, bytes: &[u8]) {
        let mut state = self.lock();
        state.bytes.extend_from_slice(bytes);
        if state.bytes.len() > STDERR_TAIL {
            let excess = state.bytes.len() - STDERR_TAIL;
            state.bytes.drain(..excess);
        }
    }

    fn clear(&self) {
        self.lock().bytes.clear();
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.lock().bytes).into_owned()
    }

    /// Waits until the worker's stderr reached its end, so the tail is complete.
    fn wait_closed(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !self.lock().closed && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_is_shareable_across_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<WorkerPool>();
    }

    #[test]
    fn pool_size_is_bounded_by_rayon() {
        let pool = WorkerPool::new(Arc::new(ToolLocator::with_root(std::env::temp_dir())), usize::MAX);
        assert!(pool.max_per_host <= rayon::current_num_threads());
        assert_eq!(WorkerPool::new(Arc::new(ToolLocator::with_root(std::env::temp_dir())), 0).max_per_host, 1);
    }

    #[test]
    fn crash_details_are_short() {
        assert_eq!(last_line("a\nlast one\n\n"), Some("last one".into()));
        assert_eq!(last_line("  \n"), None);
        let long = "x".repeat(1000);
        let line = last_line(&long).unwrap();
        assert!(line.ends_with('…') && line.chars().count() == 301);
        assert!(mentions_out_of_memory("memory allocation of 1073741824 bytes failed"));
        assert!(mentions_out_of_memory("terminate called after throwing an instance of 'std::bad_alloc'"));
        assert!(!mentions_out_of_memory("segmentation fault"));
    }

    #[test]
    fn only_worker_hosts_have_slots() {
        assert_eq!(slot_index(SandboxHost::Worker), Some(0));
        assert_eq!(slot_index(SandboxHost::WorkerGpl), Some(1));
        assert_eq!(slot_index(SandboxHost::InProcess), None);
        assert_eq!(slot_index(SandboxHost::ExternalTool), None);
    }
}
