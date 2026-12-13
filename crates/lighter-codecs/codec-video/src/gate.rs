//! Bounds concurrent software video encodes by memory.
//!
//! The core decides how many threads a job may use (`__threads`) and how many video jobs run at
//! once (no more than the hardware-encoder slots, 1-4). A software x265/SVT-AV1 encode still holds
//! hundreds of MB to GBs of frames whatever its thread count, so on smaller machines this gate lets
//! fewer of them run side by side than the core would start: one per 12 cores, at least one.

use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use lighter_plugin_sdk::CodecError;

use crate::ffmpeg::Job;

/// Cores one software encoder can keep busy at typical resolutions.
const CORES_PER_ENCODE: usize = 12;

pub(crate) struct Gate {
    capacity: usize,
    in_use: Mutex<usize>,
    freed: Condvar,
}

/// A held slot; released on drop.
pub(crate) struct Permit<'g> {
    gate: &'g Gate,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut in_use = self.gate.in_use.lock().unwrap_or_else(PoisonError::into_inner);
        *in_use -= 1;
        self.gate.freed.notify_one();
    }
}

impl Gate {
    fn new(cores: usize) -> Self {
        // One core stays with the UI thread.
        let usable = cores.saturating_sub(1).max(1);
        let capacity = (usable / CORES_PER_ENCODE).max(1);
        Self { capacity, in_use: Mutex::new(0), freed: Condvar::new() }
    }

    /// Waits for a slot, giving up when the job is cancelled.
    pub(crate) fn acquire(&self, job: &Job<'_>) -> Result<Permit<'_>, CodecError> {
        let mut in_use = self.in_use.lock().unwrap_or_else(PoisonError::into_inner);
        while *in_use >= self.capacity {
            if job.cancelled() {
                return Err(CodecError::Cancelled);
            }
            in_use =
                self.freed.wait_timeout(in_use, Duration::from_millis(200)).unwrap_or_else(PoisonError::into_inner).0;
        }
        job.check()?;
        *in_use += 1;
        Ok(Permit { gate: self })
    }
}

pub(crate) fn software() -> &'static Gate {
    static GATE: OnceLock<Gate> = OnceLock::new();
    GATE.get_or_init(|| Gate::new(std::thread::available_parallelism().map_or(4, |n| n.get())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::NullSink;

    #[test]
    fn sizing() {
        assert_eq!(Gate::new(32).capacity, 2);
        assert_eq!(Gate::new(8).capacity, 1);
        assert_eq!(Gate::new(1).capacity, 1);
        assert_eq!(Gate::new(64).capacity, 5);
    }

    #[test]
    fn permits_bound_and_release() {
        let gate = Gate::new(2);
        let job = Job::new(&NullSink);
        let held = gate.acquire(&job).unwrap();
        std::thread::scope(|s| {
            let waiter = s.spawn(|| gate.acquire(&Job::new(&NullSink)).map(|_| ()));
            std::thread::sleep(Duration::from_millis(50));
            drop(held);
            waiter.join().unwrap().unwrap();
        });
        assert_eq!(*gate.in_use.lock().unwrap(), 0);
    }

    struct Cancelled;
    impl lighter_plugin_sdk::ProgressSink for Cancelled {
        fn progress(&self, _: u8) {}
        fn is_cancelled(&self) -> bool {
            true
        }
    }

    #[test]
    fn waiting_honours_cancellation() {
        let gate = Gate::new(2);
        let _held = gate.acquire(&Job::new(&NullSink)).unwrap();
        assert_eq!(gate.acquire(&Job::new(&Cancelled)).err(), Some(CodecError::Cancelled));
    }
}
