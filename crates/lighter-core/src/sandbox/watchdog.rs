//! Cancellation, timeouts and memory polling for one sandboxed run. The watchdog only kills;
//! the code reading the process notices the closed pipes and asks [`Watchdog::fired`] why.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use lighter_plugin_sdk::{CodecError, ProgressSink};

use super::format_limit;
use super::process::ProcessRef;

/// How often cancellation and limits are checked. Cancellation is visible within this time.
pub(crate) const TICK: Duration = Duration::from_millis(50);
/// After the process has exited, how long readers may stay blocked before their pipes are
/// cancelled (only relevant when another process inherited a pipe handle on Windows).
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Why the watchdog killed a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fired {
    Cancelled,
    WallTimeout(Duration),
    Stalled(Duration),
    Memory(u64),
}

impl Fired {
    /// The error reported for the file; `what` names the engine or tool.
    pub fn error(self, what: &str) -> CodecError {
        match self {
            Fired::Cancelled => CodecError::Cancelled,
            Fired::WallTimeout(limit) => CodecError::LimitExceeded(format!(
                "{what} did not finish within {} s (the limit grows with file size)",
                limit.as_secs()
            )),
            Fired::Stalled(limit) => {
                CodecError::LimitExceeded(format!("{what} made no progress for {} s", limit.as_secs()))
            }
            Fired::Memory(limit) => {
                CodecError::LimitExceeded(format!("{what} needed more than its {} memory limit", format_limit(limit)))
            }
        }
    }
}

pub(crate) struct Watchdog<'a> {
    sink: &'a dyn ProgressSink,
    start: Instant,
    last_activity_ms: AtomicU64,
    wall: Option<Duration>,
    stall: Duration,
    /// 0 when uncapped.
    memory_limit: u64,
    /// Poll resident memory where the OS cannot cap it (macOS, Linux hardware tools).
    poll_resident: bool,
    fired: Mutex<Option<Fired>>,
    /// The OS already reported the exit, so [`Watchdog::check_memory`] need not wait for it.
    exit_reported: AtomicBool,
    done: AtomicBool,
}

impl<'a> Watchdog<'a> {
    pub fn new(sink: &'a dyn ProgressSink, wall: Option<Duration>, stall: Duration) -> Self {
        Self {
            sink,
            start: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            wall,
            stall: stall.max(TICK),
            memory_limit: 0,
            poll_resident: false,
            fired: Mutex::new(None),
            exit_reported: AtomicBool::new(false),
            done: AtomicBool::new(false),
        }
    }

    /// Reports allocations beyond `limit` as [`Fired::Memory`]; with `poll_resident` the limit is
    /// also enforced by sampling resident memory.
    pub fn with_memory(mut self, limit: u64, poll_resident: bool) -> Self {
        self.memory_limit = limit;
        self.poll_resident = poll_resident && limit > 0;
        self
    }

    /// Records that the process did something (sent a frame, wrote output, read input).
    pub fn touch(&self) {
        self.last_activity_ms.store(self.elapsed_ms(), Ordering::Relaxed);
    }

    /// Checks every condition once; kills the process and records the reason when one holds.
    pub fn check(&self, process: ProcessRef) -> Option<Fired> {
        if let Some(fired) = self.fired() {
            return Some(fired);
        }
        let reason = self.evaluate(|| self.over_memory(process));
        if let Some(reason) = reason {
            self.record(reason);
            process.kill();
        }
        reason
    }

    /// After the process died on its own: was it the memory cap? Records the reason if so.
    pub fn check_memory(&self, process: ProcessRef) -> Option<Fired> {
        if let Some(fired) = self.fired() {
            return Some(fired);
        }
        let waits = self.memory_limit > 0 && !self.exit_reported.load(Ordering::Relaxed);
        let fired = (self.memory_limit > 0 && process.job_events(waits).memory_exceeded)
            .then_some(Fired::Memory(self.memory_limit));
        if let Some(fired) = fired {
            self.record(fired);
        }
        fired
    }

    fn over_memory(&self, process: ProcessRef) -> bool {
        if self.memory_limit == 0 {
            return false;
        }
        let events = process.job_events(false);
        if events.exited {
            self.exit_reported.store(true, Ordering::Relaxed);
        }
        events.memory_exceeded
            || (self.poll_resident && process.resident_bytes().is_some_and(|rss| rss > self.memory_limit))
    }

    fn evaluate(&self, over_memory: impl FnOnce() -> bool) -> Option<Fired> {
        let now_ms = self.elapsed_ms();
        if self.sink.is_cancelled() {
            Some(Fired::Cancelled)
        } else if over_memory() {
            Some(Fired::Memory(self.memory_limit))
        } else if let Some(wall) = self.wall.filter(|wall| now_ms >= wall.as_millis() as u64) {
            Some(Fired::WallTimeout(wall))
        } else if now_ms.saturating_sub(self.last_activity_ms.load(Ordering::Relaxed)) >= self.stall.as_millis() as u64
        {
            Some(Fired::Stalled(self.stall))
        } else {
            None
        }
    }

    fn record(&self, fired: Fired) {
        let mut slot = self.fired.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert(fired);
    }

    /// Body of the scoped guard thread: checks every [`TICK`] until [`Watchdog::stop`].
    pub fn guard(&self, process: ProcessRef) {
        let mut exited_at: Option<Instant> = None;
        loop {
            thread::park_timeout(TICK);
            if self.done.load(Ordering::Acquire) {
                return;
            }
            self.check(process);
            if process.has_exited() {
                let since = *exited_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= EXIT_GRACE {
                    process.cancel_pipe_reads();
                }
            }
        }
    }

    /// Ends [`Watchdog::guard`]; the caller unparks the guard thread.
    pub fn stop(&self) {
        self.done.store(true, Ordering::Release);
    }

    pub fn fired(&self) -> Option<Fired> {
        *self.fired.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

/// Runs `work` while a guard thread enforces `watchdog` on `process`.
pub(crate) fn guarded<T>(watchdog: &Watchdog<'_>, process: ProcessRef, work: impl FnOnce() -> T) -> std::io::Result<T> {
    thread::scope(|scope| {
        let guard = thread::Builder::new()
            .name("lighter-sandbox-watchdog".into())
            .spawn_scoped(scope, || watchdog.guard(process))?;
        // Stops the guard even when `work` unwinds; the scope would otherwise wait for it forever.
        let _stop = StopOnDrop { watchdog, guard: guard.thread() };
        Ok(work())
    })
}

struct StopOnDrop<'a, 'b> {
    watchdog: &'a Watchdog<'b>,
    guard: &'a thread::Thread,
}

impl Drop for StopOnDrop<'_, '_> {
    fn drop(&mut self) {
        self.watchdog.stop();
        self.guard.unpark();
    }
}

/// Kills the process if the current thread unwinds (a panicking callback) so that threads blocked
/// on its pipes return and the panic can propagate.
pub(crate) struct KillOnUnwind(pub ProcessRef);

impl Drop for KillOnUnwind {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Flag(AtomicBool);
    impl ProgressSink for Flag {
        fn progress(&self, _: u8) {}
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn errors_name_the_limit() {
        assert_eq!(Fired::Cancelled.error("x"), CodecError::Cancelled);
        assert!(Fired::WallTimeout(Duration::from_secs(130)).error("mozjpeg").to_string().contains("130 s"));
        assert!(Fired::Stalled(Duration::from_secs(60)).error("ffmpeg").to_string().contains("no progress for 60 s"));
        assert!(Fired::Memory(2 << 30).error("libjxl").to_string().contains("2 GiB"));
    }

    #[test]
    fn limits_are_detected() {
        let sink = Flag(AtomicBool::new(false));
        let watchdog = Watchdog::new(&sink, None, Duration::from_millis(100)).with_memory(1000, true);
        assert_eq!(watchdog.evaluate(|| false), None);
        assert_eq!(watchdog.evaluate(|| true), Some(Fired::Memory(1000)));
        thread::sleep(Duration::from_millis(150));
        assert_eq!(watchdog.evaluate(|| false), Some(Fired::Stalled(Duration::from_millis(100))));
        watchdog.touch();
        assert_eq!(watchdog.evaluate(|| false), None);
        sink.0.store(true, Ordering::Relaxed);
        assert_eq!(watchdog.evaluate(|| true), Some(Fired::Cancelled), "cancellation wins");

        let sink = Flag(AtomicBool::new(false));
        let watchdog = Watchdog::new(&sink, Some(Duration::from_millis(50)), Duration::from_secs(60));
        thread::sleep(Duration::from_millis(80));
        assert_eq!(watchdog.evaluate(|| false), Some(Fired::WallTimeout(Duration::from_millis(50))));
    }

    #[test]
    fn the_first_reason_is_kept() {
        let sink = Flag(AtomicBool::new(false));
        let watchdog = Watchdog::new(&sink, None, Duration::from_secs(1));
        watchdog.record(Fired::Cancelled);
        watchdog.record(Fired::Memory(1));
        assert_eq!(watchdog.fired(), Some(Fired::Cancelled));
    }
}
