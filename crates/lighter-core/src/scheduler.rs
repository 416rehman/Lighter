//! The three execution pools and job dispatch.
//!
//! - I/O and discovery: a small tokio runtime (timers, debounced re-apply, async waiting) and a
//!   bounded rayon pool for directory walks and header sniffing.
//! - Compute: a rayon pool of `max(1, cores - 1)` threads so one core stays free for the UI.
//!   Those threads are the CPU budget `B`; Eco mode halves it on battery.
//!   Each job takes `t = clamp(B / runnable_jobs, 1, B)` slots when it starts and passes `t` to its
//!   codec as `__threads`, so a lone 4 GB video gets the whole machine, a folder of PNGs gets one
//!   thread per file, and the threads of all running jobs never add up to more than `B`.
//! - Hardware video: a resizable counting semaphore (default 2, 1-4) that video jobs hold; the
//!   dispatcher also never runs more video jobs than there are slots, so queued 4K encodes never
//!   occupy compute threads that image and document jobs could use.
//!
//! Dispatch is priority-ordered: interactive jobs (single files, clipboard, live re-apply) run
//! before bulk work; bulk sources (sessions) are served round-robin. Each spawned task runs
//! exactly one job, so a codec's own nested rayon work can never get stuck behind a long chain
//! of other jobs stolen onto its thread.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use crate::files::FileId;
use crate::power;

/// Something that can run one file's job.
pub(crate) trait Runner: Send + Sync {
    /// Runs the job with `threads` CPU slots (the codec's `__threads`).
    fn run(&self, file: FileId, threads: usize);
}

/// A queue of bulk jobs (one per session).
pub(crate) trait BulkSource: Send + Sync {
    /// Next job of this source, or `None` when it has nothing ready.
    fn pop_bulk(&self) -> Option<(FileId, bool)>;
    /// Jobs still waiting in this source (an upper bound is fine: it only sizes thread shares).
    fn queued(&self) -> usize;
    fn as_runner(self: Arc<Self>) -> Arc<dyn Runner>;
    /// Set while the source is in the scheduler's round-robin list.
    fn registered(&self) -> &AtomicBool;
}

pub(crate) struct Job {
    pub(crate) runner: Arc<dyn Runner>,
    pub(crate) file: FileId,
    pub(crate) video: bool,
}

/// Resizable counting semaphore for hardware video encoder sessions.
#[derive(Debug)]
pub struct HwSemaphore {
    state: Mutex<(usize, usize)>,
    cv: Condvar,
}

/// One hardware video slot; released on drop.
#[derive(Debug)]
pub struct HwPermit(Arc<HwSemaphore>);

impl HwSemaphore {
    pub fn new(capacity: usize) -> Arc<HwSemaphore> {
        Arc::new(HwSemaphore { state: Mutex::new((0, capacity.clamp(1, 4))), cv: Condvar::new() })
    }

    /// Blocks until a slot is free.
    pub fn acquire(self: &Arc<Self>) -> HwPermit {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while s.0 >= s.1 {
            s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.0 += 1;
        HwPermit(Arc::clone(self))
    }

    pub fn try_acquire(self: &Arc<Self>) -> Option<HwPermit> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.0 >= s.1 {
            return None;
        }
        s.0 += 1;
        Some(HwPermit(Arc::clone(self)))
    }

    /// Changes the number of slots (1-4). Holders above a lowered limit finish normally.
    pub fn set_capacity(&self, capacity: usize) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.1 = capacity.clamp(1, 4);
        self.cv.notify_all();
    }

    pub fn capacity(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1
    }

    pub fn in_use(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0
    }
}

impl Drop for HwPermit {
    fn drop(&mut self) {
        let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        s.0 = s.0.saturating_sub(1);
        self.0.cv.notify_one();
    }
}

struct State {
    interactive: VecDeque<Job>,
    deferred_video: VecDeque<Job>,
    bulk: VecDeque<Arc<dyn BulkSource>>,
    active: usize,
    /// CPU slots held by running jobs (the sum of their `__threads`).
    slots: usize,
    video_active: usize,
    shutdown: bool,
}

impl State {
    fn queued(&self) -> usize {
        self.interactive.len() + self.deferred_video.len() + self.bulk.iter().map(|s| s.queued()).sum::<usize>()
    }
}

/// CPU slots for a job dispatched while `runnable` jobs (queued plus running, this one included)
/// share a budget of `budget` slots of which `free` are not held.
pub fn thread_share(budget: usize, runnable: usize, free: usize) -> usize {
    let budget = budget.max(1);
    (budget / runnable.max(1)).clamp(1, budget).min(free.max(1))
}

/// Sizes of the pools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSizes {
    pub compute_threads: usize,
    pub io_threads: usize,
}

impl PoolSizes {
    /// `max(1, cores - 1)` compute threads; I/O threads = min(cores, 16), at least 2.
    pub fn for_this_machine() -> PoolSizes {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        PoolSizes { compute_threads: cores.saturating_sub(1).max(1), io_threads: cores.clamp(2, 16) }
    }
}

/// The pools and the dispatcher, shared by every session of an engine.
pub struct Scheduler {
    compute: rayon::ThreadPool,
    io: rayon::ThreadPool,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    handle: tokio::runtime::Handle,
    state: Mutex<State>,
    idle: Condvar,
    /// CPU slots `B` (≤ compute threads); lowered by Eco mode and the `workers` setting.
    limit: AtomicUsize,
    /// User/config limit before Eco mode.
    base_limit: AtomicUsize,
    eco_on_battery: AtomicBool,
    on_battery: AtomicBool,
    hw: Arc<HwSemaphore>,
    sizes: PoolSizes,
    me: Weak<Scheduler>,
}

impl std::fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scheduler").field("sizes", &self.sizes).field("limit", &self.limit()).finish()
    }
}

/// The pools could not be created.
#[derive(Debug, thiserror::Error)]
#[error("could not start Lighter's worker threads: {0}")]
pub struct SchedulerError(String);

impl Scheduler {
    /// `workers`: the CPU budget `B` (`None` = pool size). `hw_video`: encoder slots (1-4).
    pub fn new(
        sizes: PoolSizes,
        workers: Option<usize>,
        hw_video: usize,
        eco_on_battery: bool,
    ) -> Result<Arc<Scheduler>, SchedulerError> {
        let compute = rayon::ThreadPoolBuilder::new()
            .num_threads(sizes.compute_threads)
            .thread_name(|i| format!("lighter-compute-{i}"))
            .build()
            .map_err(|e| SchedulerError(e.to_string()))?;
        let io = rayon::ThreadPoolBuilder::new()
            .num_threads(sizes.io_threads)
            .thread_name(|i| format!("lighter-io-{i}"))
            .build()
            .map_err(|e| SchedulerError(e.to_string()))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(sizes.io_threads.max(4))
            .thread_name("lighter-async")
            .enable_time()
            .build()
            .map_err(|e| SchedulerError(e.to_string()))?;
        let handle = runtime.handle().clone();
        let base = workers.unwrap_or(sizes.compute_threads).clamp(1, sizes.compute_threads);
        let scheduler = Arc::new_cyclic(|me| Scheduler {
            compute,
            io,
            runtime: Mutex::new(Some(runtime)),
            handle,
            state: Mutex::new(State {
                interactive: VecDeque::new(),
                deferred_video: VecDeque::new(),
                bulk: VecDeque::new(),
                active: 0,
                slots: 0,
                video_active: 0,
                shutdown: false,
            }),
            idle: Condvar::new(),
            limit: AtomicUsize::new(base),
            base_limit: AtomicUsize::new(base),
            eco_on_battery: AtomicBool::new(eco_on_battery),
            on_battery: AtomicBool::new(false),
            hw: HwSemaphore::new(hw_video),
            sizes,
            me: me.clone(),
        });
        scheduler.refresh_power();
        scheduler.start_power_monitor();
        Ok(scheduler)
    }

    pub fn sizes(&self) -> PoolSizes {
        self.sizes
    }

    /// Handle of the async runtime (timers, async waits).
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    /// The I/O pool used for walks and header reads.
    pub fn io_pool(&self) -> &rayon::ThreadPool {
        &self.io
    }

    pub fn hw_video(&self) -> &Arc<HwSemaphore> {
        &self.hw
    }

    /// Current CPU budget `B`: the most slots (threads) running jobs hold together.
    pub fn limit(&self) -> usize {
        self.limit.load(Ordering::Acquire)
    }

    pub fn on_battery(&self) -> bool {
        self.on_battery.load(Ordering::Acquire)
    }

    /// Applies `[performance]` settings.
    pub fn configure(&self, workers: Option<usize>, hw_video: usize, eco_on_battery: bool) {
        let base = workers.unwrap_or(self.sizes.compute_threads).clamp(1, self.sizes.compute_threads);
        self.base_limit.store(base, Ordering::Release);
        self.eco_on_battery.store(eco_on_battery, Ordering::Release);
        self.hw.set_capacity(hw_video);
        self.recompute_limit();
    }

    fn recompute_limit(&self) {
        let base = self.base_limit.load(Ordering::Acquire);
        let eco = self.eco_on_battery.load(Ordering::Acquire) && self.on_battery.load(Ordering::Acquire);
        let limit = if eco { (base / 2).max(1) } else { base };
        let old = self.limit.swap(limit, Ordering::AcqRel);
        if limit > old {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.fill(&mut st);
        }
    }

    /// Re-reads the power source and adjusts Eco mode.
    pub fn refresh_power(&self) {
        let battery = power::power_source().on_battery();
        if self.on_battery.swap(battery, Ordering::AcqRel) != battery {
            tracing::info!(on_battery = battery, "power source changed");
        }
        self.recompute_limit();
    }

    fn start_power_monitor(&self) {
        let me = self.me.clone();
        self.handle.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(s) = me.upgrade() else { break };
                // The power query is a syscall or a few sysfs reads; keep it off the async workers.
                let _ = tokio::task::spawn_blocking(move || s.refresh_power()).await;
            }
        });
    }

    /// Queues interactive jobs (they run before bulk work). Jobs that arrive together are queued
    /// together, so their thread shares account for each other.
    pub(crate) fn push_interactive(&self, jobs: impl IntoIterator<Item = Job>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return;
        }
        st.interactive.extend(jobs);
        self.fill(&mut st);
    }

    /// Tells the dispatcher that `source` has bulk work.
    pub(crate) fn notify_bulk(&self, source: Arc<dyn BulkSource>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return;
        }
        if !source.registered().swap(true, Ordering::AcqRel) {
            st.bulk.push_back(source);
        }
        self.fill(&mut st);
    }

    fn pick(&self, st: &mut State) -> Option<Job> {
        let video_free = |st: &State| st.video_active < self.hw.capacity();
        while let Some(job) = st.interactive.pop_front() {
            if job.video && !video_free(st) {
                st.deferred_video.push_back(job);
                continue;
            }
            return Some(job);
        }
        if video_free(st)
            && let Some(job) = st.deferred_video.pop_front()
        {
            return Some(job);
        }
        let mut budget = 1024;
        while budget > 0 {
            let source = st.bulk.pop_front()?;
            match source.pop_bulk() {
                Some((file, video)) => {
                    let runner = Arc::clone(&source).as_runner();
                    st.bulk.push_back(source);
                    let job = Job { runner, file, video };
                    if video && !video_free(st) {
                        st.deferred_video.push_back(job);
                        budget -= 1;
                        continue;
                    }
                    return Some(job);
                }
                None => source.registered().store(false, Ordering::Release),
            }
        }
        None
    }

    fn fill(&self, st: &mut State) {
        let budget = self.limit();
        while !st.shutdown && st.slots < budget {
            let Some(me) = self.me.upgrade() else { break };
            let Some(job) = self.pick(st) else { break };
            let threads = thread_share(budget, st.active + 1 + st.queued(), budget - st.slots);
            st.active += 1;
            st.slots += threads;
            if job.video {
                st.video_active += 1;
            }
            self.compute.spawn(move || me.execute(job, threads));
        }
    }

    fn execute(self: Arc<Self>, job: Job, threads: usize) {
        struct Done<'a> {
            sched: &'a Scheduler,
            video: bool,
            threads: usize,
        }
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                let mut st = self.sched.state.lock().unwrap_or_else(|e| e.into_inner());
                st.active -= 1;
                st.slots -= self.threads;
                if self.video {
                    st.video_active -= 1;
                }
                self.sched.fill(&mut st);
                if st.active == 0 {
                    self.sched.idle.notify_all();
                }
            }
        }
        let _done = Done { sched: &self, video: job.video, threads };
        let Job { runner, file, .. } = job;
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner.run(file, threads))).is_err() {
            tracing::error!(file = file.0, "job runner panicked; the file was left unchanged");
        }
    }

    /// Jobs currently running.
    pub fn active(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    /// CPU slots held by running jobs (never more than [`Scheduler::limit`] once a lowered
    /// limit has drained).
    pub fn slots_in_use(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).slots
    }

    /// Blocks until no job runs and nothing is queued, or `timeout` passes. True when idle.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now().checked_add(timeout);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let queued = !st.interactive.is_empty() || !st.deferred_video.is_empty() || !st.bulk.is_empty();
            if st.active == 0 && !queued {
                return true;
            }
            let left = match deadline {
                Some(d) => match d.checked_duration_since(std::time::Instant::now()) {
                    Some(left) if !left.is_zero() => left,
                    _ => return false,
                },
                None => Duration::from_secs(3600),
            };
            st = self.idle.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Drops queued work of every source matching `keep == false`.
    pub(crate) fn retain(&self, keep: impl Fn(&Job) -> bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.interactive.retain(&keep);
        st.deferred_video.retain(&keep);
    }

    /// Stops dispatching; running jobs finish (they observe their cancellation flags).
    pub fn shutdown(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            st.interactive.clear();
            st.deferred_video.clear();
            for s in st.bulk.drain(..) {
                s.registered().store(false, Ordering::Release);
            }
        }
        if let Some(rt) = self.runtime.lock().unwrap_or_else(|e| e.into_inner()).take() {
            rt.shutdown_background();
        }
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            rt.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    struct Recorder {
        order: Mutex<Vec<u32>>,
        threads: Mutex<Vec<(u32, usize)>>,
        running: AtomicUsize,
        max_running: AtomicUsize,
        running_threads: AtomicUsize,
        max_threads: AtomicUsize,
        video_running: AtomicUsize,
        max_video: AtomicUsize,
        delay: Duration,
        pending: Mutex<VecDeque<(FileId, bool)>>,
        registered: AtomicBool,
        gate: Mutex<bool>,
        gate_cv: Condvar,
    }

    impl Recorder {
        fn new(delay: Duration) -> Arc<Recorder> {
            Arc::new(Recorder {
                order: Mutex::new(Vec::new()),
                threads: Mutex::new(Vec::new()),
                running: AtomicUsize::new(0),
                max_running: AtomicUsize::new(0),
                running_threads: AtomicUsize::new(0),
                max_threads: AtomicUsize::new(0),
                video_running: AtomicUsize::new(0),
                max_video: AtomicUsize::new(0),
                delay,
                pending: Mutex::new(VecDeque::new()),
                registered: AtomicBool::new(false),
                gate: Mutex::new(true),
                gate_cv: Condvar::new(),
            })
        }
    }

    impl Runner for Recorder {
        fn run(&self, file: FileId, threads: usize) {
            let mut open = self.gate.lock().unwrap();
            while !*open {
                open = self.gate_cv.wait(open).unwrap();
            }
            drop(open);
            self.threads.lock().unwrap().push((file.0, threads));
            let n = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_running.fetch_max(n, Ordering::SeqCst);
            let t = self.running_threads.fetch_add(threads, Ordering::SeqCst) + threads;
            self.max_threads.fetch_max(t, Ordering::SeqCst);
            let video = file.0 >= 1000;
            if video {
                let v = self.video_running.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_video.fetch_max(v, Ordering::SeqCst);
            }
            std::thread::sleep(self.delay);
            self.order.lock().unwrap().push(file.0);
            if video {
                self.video_running.fetch_sub(1, Ordering::SeqCst);
            }
            self.running_threads.fetch_sub(threads, Ordering::SeqCst);
            self.running.fetch_sub(1, Ordering::SeqCst);
            if file.0 == 999_999 {
                panic!("runner panics are contained");
            }
        }
    }

    impl BulkSource for Recorder {
        fn pop_bulk(&self) -> Option<(FileId, bool)> {
            self.pending.lock().unwrap().pop_front()
        }
        fn queued(&self) -> usize {
            self.pending.lock().unwrap().len()
        }
        fn as_runner(self: Arc<Self>) -> Arc<dyn Runner> {
            self
        }
        fn registered(&self) -> &AtomicBool {
            &self.registered
        }
    }

    fn sched(threads: usize, hw: usize) -> Arc<Scheduler> {
        Scheduler::new(PoolSizes { compute_threads: threads, io_threads: 2 }, None, hw, false).unwrap()
    }

    #[test]
    fn thread_shares_follow_the_budget_formula() {
        assert_eq!(thread_share(8, 1, 8), 8, "a lone job gets the whole machine");
        assert_eq!(thread_share(8, 2, 8), 4);
        assert_eq!(thread_share(8, 3, 8), 2);
        assert_eq!(thread_share(8, 10_000, 8), 1, "a big batch gets one thread per file");
        assert_eq!(thread_share(8, 1, 3), 3, "never more than the free slots");
        assert_eq!(thread_share(8, 0, 0), 1);
        assert_eq!(thread_share(0, 5, 0), 1);
    }

    #[test]
    fn a_lone_job_gets_the_whole_budget_and_batches_one_thread_each() {
        let s = sched(6, 2);
        let r = Recorder::new(Duration::from_millis(2));
        r.pending.lock().unwrap().push_back((FileId(7), false));
        s.notify_bulk(r.clone());
        assert!(s.wait_idle(Duration::from_secs(10)));
        assert_eq!(*r.threads.lock().unwrap(), vec![(7, 6)]);

        let r = Recorder::new(Duration::from_millis(3));
        r.pending.lock().unwrap().extend((0..60).map(|i| (FileId(i), false)));
        s.notify_bulk(r.clone());
        assert!(s.wait_idle(Duration::from_secs(20)));
        let threads = r.threads.lock().unwrap().clone();
        assert_eq!(threads.len(), 60);
        assert!(threads[..30].iter().all(|&(_, t)| t == 1), "{threads:?}");
        assert!(r.max_threads.load(Ordering::SeqCst) <= 6, "threads never exceed the budget");
        assert!(r.max_running.load(Ordering::SeqCst) >= 2, "files ran side by side");
        assert_eq!(s.slots_in_use(), 0);
    }

    #[test]
    fn interactive_jobs_queued_together_share_the_budget() {
        let s = sched(4, 2);
        let r = Recorder::new(Duration::from_millis(2));
        let runner: Arc<dyn Runner> = r.clone();
        s.push_interactive((0..8).map(|i| Job { runner: Arc::clone(&runner), file: FileId(i), video: false }));
        assert!(s.wait_idle(Duration::from_secs(10)));
        let threads = r.threads.lock().unwrap().clone();
        assert_eq!(threads.len(), 8);
        assert!(threads[..4].iter().all(|&(_, t)| t == 1), "{threads:?}");
        assert!(r.max_threads.load(Ordering::SeqCst) <= 4);
    }

    #[test]
    fn interactive_jobs_jump_the_bulk_queue() {
        let s = sched(1, 2);
        let r = Recorder::new(Duration::from_millis(2));
        *r.gate.lock().unwrap() = false;
        r.pending.lock().unwrap().extend((0..20).map(|i| (FileId(i), false)));
        s.notify_bulk(r.clone());
        s.push_interactive([Job { runner: r.clone(), file: FileId(500), video: false }]);
        *r.gate.lock().unwrap() = true;
        r.gate_cv.notify_all();
        assert!(s.wait_idle(Duration::from_secs(10)));
        let order = r.order.lock().unwrap().clone();
        assert_eq!(order.len(), 21);
        let pos = order.iter().position(|&f| f == 500).unwrap();
        assert!(pos <= 1, "interactive job ran at position {pos}: {order:?}");
    }

    #[test]
    fn concurrency_and_video_limits_hold() {
        let s = sched(6, 2);
        let r = Recorder::new(Duration::from_millis(15));
        r.pending.lock().unwrap().extend((0..12).map(|i| (FileId(1000 + i), true)));
        r.pending.lock().unwrap().extend((0..24).map(|i| (FileId(i), false)));
        s.notify_bulk(r.clone());
        assert!(s.wait_idle(Duration::from_secs(20)));
        assert_eq!(r.order.lock().unwrap().len(), 36);
        assert!(r.max_running.load(Ordering::SeqCst) <= 6);
        assert!(r.max_threads.load(Ordering::SeqCst) <= 6);
        assert!(r.max_video.load(Ordering::SeqCst) <= 2, "video jobs bounded by HW slots");
        assert!(r.max_running.load(Ordering::SeqCst) >= 3, "images ran alongside videos");
    }

    #[test]
    fn eco_and_worker_limits() {
        let s = sched(8, 2);
        s.configure(Some(4), 3, true);
        assert_eq!(s.limit(), if s.on_battery() { 2 } else { 4 });
        assert_eq!(s.hw_video().capacity(), 3);
        s.configure(Some(100), 9, false);
        assert_eq!(s.limit(), 8, "clamped to the pool");
        assert_eq!(s.hw_video().capacity(), 4, "clamped to 1-4");
        let r = Recorder::new(Duration::from_millis(5));
        s.configure(Some(2), 2, false);
        r.pending.lock().unwrap().extend((0..10).map(|i| (FileId(i), false)));
        s.notify_bulk(r.clone());
        assert!(s.wait_idle(Duration::from_secs(10)));
        assert!(r.max_running.load(Ordering::SeqCst) <= 2);
        assert!(r.max_threads.load(Ordering::SeqCst) <= 2);
    }

    #[test]
    fn panics_do_not_leak_slots() {
        let s = sched(2, 2);
        let r = Recorder::new(Duration::ZERO);
        r.pending.lock().unwrap().extend([(FileId(999_999), false), (FileId(1), false), (FileId(2), false)]);
        s.notify_bulk(r.clone());
        assert!(s.wait_idle(Duration::from_secs(10)));
        assert_eq!(s.active(), 0);
        assert_eq!(s.slots_in_use(), 0);
        assert_eq!(r.order.lock().unwrap().len(), 3);
    }

    #[test]
    fn hw_semaphore_blocks_and_resizes() {
        let sem = HwSemaphore::new(1);
        let a = sem.acquire();
        assert!(sem.try_acquire().is_none());
        let got = Arc::new(AtomicU32::new(0));
        let t = {
            let sem = sem.clone();
            let got = got.clone();
            std::thread::spawn(move || {
                let _p = sem.acquire();
                got.store(1, Ordering::SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(got.load(Ordering::SeqCst), 0);
        sem.set_capacity(2);
        t.join().unwrap();
        assert_eq!(got.load(Ordering::SeqCst), 1);
        drop(a);
        assert_eq!(sem.in_use(), 0);
    }
}
