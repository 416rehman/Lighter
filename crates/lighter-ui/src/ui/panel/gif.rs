//! GIF playback for the selected file. Dropping the receiver also releases a blocked worker.

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use crate::backend::{Preview, Waker};
use crate::ui::compare::as_preview;
use codec_images::display;
use lighter_plugin_sdk::CodecError;

const MAX_INPUT: u64 = 128 << 20;
const CACHE_BYTES: usize = 32 << 20;
const EDGE: u32 = 480;
const MIN_DELAY_MS: u32 = 20;

type Frame = (Preview, u32);

pub(super) struct Playback {
    frames: mpsc::Receiver<Frame>,
    waiting: Arc<AtomicBool>,
    pub image: Option<Preview>,
    pub next: Option<f64>,
    pub reduced: bool,
}

impl Playback {
    pub fn start(path: PathBuf, reduced: bool, wake: Waker) -> Self {
        let (tx, frames) = mpsc::sync_channel(2);
        let waiting = Arc::new(AtomicBool::new(true));
        let notify = waiting.clone();
        let _ = std::thread::Builder::new().name("lighter-gif-preview".into()).spawn(move || {
            let mut bytes = Vec::new();
            let Ok(file) = std::fs::File::open(path) else { return };
            if file.metadata().is_ok_and(|m| m.len() > MAX_INPUT)
                || file.take(MAX_INPUT + 1).read_to_end(&mut bytes).is_err()
                || bytes.len() as u64 > MAX_INPUT
            {
                return;
            }
            let _ = stream(&bytes, |frame| {
                tx.send(frame).map_err(|_| CodecError::Cancelled)?;
                // Buffered frames already have a scheduled repaint.
                if notify.swap(false, Ordering::AcqRel) {
                    wake.wake();
                }
                if reduced { Err(CodecError::Cancelled) } else { Ok(()) }
            });
        });
        Self { frames, waiting, image: None, next: None, reduced }
    }

    pub fn advance(&mut self, now: f64) -> bool {
        if self.next.is_some_and(|t| now < t) || (self.reduced && self.image.is_some()) {
            return false;
        }
        self.waiting.store(true, Ordering::Release);
        let Ok((frame, delay_ms)) = self.frames.try_recv() else {
            self.next = None;
            return false;
        };
        self.waiting.store(false, Ordering::Release);
        self.image = Some(frame);
        // Carry small scheduling delays forward so a long GIF keeps its original pace.
        let delay = f64::from(delay_ms.max(MIN_DELAY_MS)) / 1000.;
        self.next = (!self.reduced).then(|| self.next.unwrap_or(now).max(now - delay / 2.) + delay);
        true
    }
}

fn stream(data: &[u8], mut send: impl FnMut(Frame) -> Result<(), CodecError>) -> Result<(), CodecError> {
    // Long GIFs can exceed the cache budget. Re-decode those on each loop.
    let mut cache = Vec::new();
    let mut remaining = Some(CACHE_BYTES);
    let count = display::gif_frames(data, EDGE, |image, delay| {
        let frame = (as_preview(image), delay);
        if let Some(left) = remaining {
            remaining = left.checked_sub(frame.0.rgba.len());
            if remaining.is_some() {
                cache.push(frame.clone());
            } else {
                cache.clear();
            }
        }
        send(frame)
    })?;
    let mut repeats = count.checked_sub(1);
    while repeats != Some(0) {
        if cache.is_empty() {
            display::gif_frames(data, EDGE, |image, delay| send((as_preview(image), delay)))?;
        } else {
            for frame in &cache {
                send(frame.clone())?;
            }
        }
        repeats = repeats.map(|n| n - 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_waits_for_each_deadline_and_sleeps_when_finished() {
        let (tx, frames) = mpsc::channel();
        for ms in [80, 90] {
            tx.send((Preview { width: 1, height: 1, rgba: [0, 0, 0, 255].into() }, ms)).unwrap();
        }
        drop(tx);
        let waiting = Arc::new(AtomicBool::new(true));
        let mut player = Playback { frames, waiting, image: None, next: None, reduced: false };
        assert!(player.advance(0.));
        assert!(!player.advance(0.079));
        assert!(player.advance(0.081));
        assert!((player.next.unwrap() - 0.17).abs() < 1e-6);
        assert!(!player.advance(0.18));
        assert_eq!(player.next, None);
    }
}
