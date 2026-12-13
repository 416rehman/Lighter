//! The 256-bucket loudness envelope behind the audio tile's waveform.
//!
//! Peak count: 256, the count the UI draws at every tile size (one stroke per bucket, strokes
//! at least 2 px apart) and the web page's peaks format carries. The preview contract allows at
//! most one bucket per pixel of the session's preview edge (`__preview_px`, 64-2048), so tiles
//! under 256 px get the same envelope max-pooled to that many buckets, which is what the tile
//! would draw anyway. Nothing is measured when the session has no viewer.
//!
//! Cost is bounded: files up to ~1 M frames (≈ 24 s at 44.1 kHz) decode fully; longer files seek
//! to each bucket and decode one ~2048-frame window there, so a three-hour recording costs about
//! as much as a 12-second one. Codecs Symphonia cannot decode (Opus) get the envelope from an
//! `astats` side output of the FFmpeg pass instead, which costs nothing extra.
//!
//! Values are RMS, not peak: peaks of mastered music sit at full scale everywhere and draw a flat
//! block. RMS is normalised to the 98th-percentile bucket (one click cannot flatten the rest),
//! then lifted with a 0.75 power so quiet intros stay visible; true silence (< −60 dBFS) is 0.

use symphonia::core::audio::{AudioBufferRef, SampleBuffer, SignalSpec};
use symphonia::core::codecs::{CODEC_TYPE_ALAC, CodecParameters, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{SeekMode, SeekTo};
use symphonia::core::units::Time;

use lighter_plugin_sdk::ProgressSink;

use crate::analysis::Decodable;

pub const BUCKETS: usize = 256;
const WINDOW_FRAMES: u64 = 2048;
const FULL_DECODE_FRAMES: u64 = BUCKETS as u64 * WINDOW_FRAMES * 2;
const BLOCK_FRAMES: u64 = 512;
const MAX_PACKETS_PER_WINDOW: usize = 24;
/// Decoders size buffers from these; anything larger is hostile.
const MAX_FRAMES_PER_PACKET: u64 = 1 << 20;
const MAX_CHANNELS: usize = 32;
const SILENCE_RMS: f64 = 0.001;

/// True when [`sample`] can decode this stream in-process; otherwise the FFmpeg pass measures it.
pub fn can_sample(params: &CodecParameters) -> bool {
    params.sample_rate.is_some_and(|r| (1..=768_000).contains(&r))
        && params.channels.is_some_and(|c| (1..=MAX_CHANNELS).contains(&c.count()))
        && params.max_frames_per_packet.is_none_or(|n| n <= MAX_FRAMES_PER_PACKET)
        && alac_cookie_sane(params)
        && symphonia::default::get_codecs().get_codec(params.codec).is_some()
}

/// Envelope from an in-process decode; `None` if the stream cannot be sampled or the job was
/// cancelled.
pub fn sample(mut d: Decodable, duration_s: Option<f64>, sink: &dyn ProgressSink) -> Option<Vec<u8>> {
    if !can_sample(&d.params) {
        return None;
    }
    let rate = d.params.sample_rate?;
    let mut decoder = symphonia::default::get_codecs().make(&d.params, &DecoderOptions::default()).ok()?;
    let mut meter = Meter::default();
    let total = duration_s.map(|d| (d * f64::from(rate)) as u64);

    let powers = match (total, duration_s) {
        (Some(frames), Some(duration)) if frames > FULL_DECODE_FRAMES => {
            let window_s = WINDOW_FRAMES as f64 / f64::from(rate);
            let mut powers = vec![None; BUCKETS];
            let mut failures = 0;
            for (b, slot) in powers.iter_mut().enumerate() {
                if sink.is_cancelled() {
                    return None;
                }
                let at = (duration * (b as f64 + 0.5) / BUCKETS as f64 - window_s / 2.0).max(0.0);
                let to = SeekTo::Time { time: Time::from(at), track_id: Some(d.track_id) };
                if d.reader.seek(SeekMode::Coarse, to).is_err() {
                    failures += 1;
                    if failures > BUCKETS / 4 {
                        return None;
                    }
                    continue;
                }
                decoder.reset();
                let (mut sum, mut samples, mut frames) = (0.0, 0u64, 0u64);
                for _ in 0..MAX_PACKETS_PER_WINDOW {
                    if frames >= WINDOW_FRAMES {
                        break;
                    }
                    let packet = match d.reader.next_packet() {
                        Ok(p) if p.track_id() == d.track_id => p,
                        Ok(_) => continue,
                        Err(_) => break,
                    };
                    match decoder.decode(&packet) {
                        Ok(buf) => {
                            let (s, n, f) = meter.measure(buf);
                            sum += s;
                            samples += n;
                            frames += f;
                        }
                        // The first frames after a seek may reference data before it (MP3 bit reservoir).
                        Err(SymError::DecodeError(_)) => continue,
                        Err(_) => break,
                    }
                }
                *slot = (samples > 0).then(|| sum / samples as f64);
            }
            fill_gaps(&powers)?
        }
        _ => {
            let mut blocks = Vec::new();
            let (mut sum, mut samples, mut frames, mut decoded) = (0.0, 0u64, 0u64, 0u64);
            loop {
                if sink.is_cancelled() {
                    return None;
                }
                let packet = match d.reader.next_packet() {
                    Ok(p) if p.track_id() == d.track_id => p,
                    Ok(_) => continue,
                    Err(_) => break,
                };
                match decoder.decode(&packet) {
                    Ok(buf) => {
                        let (s, n, f) = meter.measure(buf);
                        sum += s;
                        samples += n;
                        frames += f;
                        decoded += f;
                    }
                    Err(SymError::DecodeError(_)) => continue,
                    Err(_) => break,
                }
                if frames >= BLOCK_FRAMES {
                    blocks.push(sum / samples.max(1) as f64);
                    (sum, samples, frames) = (0.0, 0, 0);
                }
                // Duration was unknown and the stream is long: sampling it all would cost too much.
                if decoded > FULL_DECODE_FRAMES * 2 {
                    return None;
                }
            }
            if samples > 0 {
                blocks.push(sum / samples as f64);
            }
            if blocks.is_empty() {
                return None;
            }
            rebin(&blocks, BUCKETS)
        }
    };
    Some(shape(&powers))
}

/// ALAC's magic cookie declares the frame length the decoder allocates for.
fn alac_cookie_sane(params: &CodecParameters) -> bool {
    if params.codec != CODEC_TYPE_ALAC {
        return true;
    }
    let Some(mut cookie) = params.extra_data.as_deref() else { return false };
    // The ALACSpecificConfig may be preceded by a 12-byte `frma` atom and a 12-byte `alac` header.
    for atom in [b"frma", b"alac"] {
        if cookie.len() >= 12 && &cookie[4..8] == atom {
            cookie = &cookie[12..];
        }
    }
    cookie.get(0..4).is_some_and(|b| u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])) <= MAX_FRAMES_PER_PACKET)
}

/// Converts decoded buffers to f32 and measures them, reusing one sample buffer.
#[derive(Default)]
struct Meter {
    buf: Option<SampleBuffer<f32>>,
    capacity: u64,
    spec: Option<SignalSpec>,
}

impl Meter {
    /// `(sum of squares, samples, frames)`.
    fn measure(&mut self, decoded: AudioBufferRef<'_>) -> (f64, u64, u64) {
        let spec = *decoded.spec();
        let capacity = decoded.capacity() as u64;
        let frames = decoded.frames() as u64;
        if self.capacity < capacity || self.spec != Some(spec) {
            self.buf = Some(SampleBuffer::new(capacity, spec));
            self.capacity = capacity;
            self.spec = Some(spec);
        }
        let Some(buf) = self.buf.as_mut() else { return (0.0, 0, 0) };
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();
        let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum, samples.len() as u64, frames)
    }
}

/// Linear interpolation over buckets whose window could not be decoded.
fn fill_gaps(powers: &[Option<f64>]) -> Option<Vec<f64>> {
    let known: Vec<(usize, f64)> = powers.iter().enumerate().filter_map(|(i, p)| p.map(|p| (i, p))).collect();
    if known.len() * 2 < powers.len() {
        return None;
    }
    Some(
        (0..powers.len())
            .map(|i| match known.binary_search_by_key(&i, |k| k.0) {
                Ok(k) => known[k].1,
                Err(0) => known[0].1,
                Err(k) if k >= known.len() => known[known.len() - 1].1,
                Err(k) => {
                    let (i0, p0) = known[k - 1];
                    let (i1, p1) = known[k];
                    p0 + (p1 - p0) * (i - i0) as f64 / (i1 - i0) as f64
                }
            })
            .collect(),
    )
}

/// Averages equal-duration mean-square values into `n` buckets (or repeats when there are fewer).
pub fn rebin(values: &[f64], n: usize) -> Vec<f64> {
    let m = values.len();
    (0..n)
        .map(|i| {
            let start = (i * m / n).min(m - 1);
            let end = ((i + 1) * m / n).clamp(start + 1, m);
            values[start..end].iter().sum::<f64>() / (end - start) as f64
        })
        .collect()
}

/// Mean-square bucket powers → 0-255 display envelope.
pub fn shape(powers: &[f64]) -> Vec<u8> {
    let rms: Vec<f64> = powers.iter().map(|p| p.max(0.0).sqrt()).collect();
    let mut sorted = rms.clone();
    sorted.sort_by(f64::total_cmp);
    let reference = sorted.get(((sorted.len().max(1) - 1) as f64 * 0.98) as usize).copied().unwrap_or(0.0);
    if reference < SILENCE_RMS {
        return vec![0; rms.len()];
    }
    rms.iter()
        .map(
            |&r| {
                if r < SILENCE_RMS { 0 } else { ((r / reference).min(1.0).powf(0.75) * 255.0).round().max(1.0) as u8 }
            },
        )
        .collect()
}

/// Mean-square values from FFmpeg `astats` + `ametadata=print` output.
pub fn parse_astats(text: &str) -> Vec<f64> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("lavfi.astats.Overall.RMS_level="))
        .map(|db| match db.trim().parse::<f64>() {
            Ok(db) if db.is_finite() => 10f64.powf(db / 10.0),
            _ => 0.0,
        })
        .collect()
}

/// Envelope from `astats` output; `None` when it holds no measurements.
pub fn from_astats(text: &str) -> Option<Vec<u8>> {
    let values = parse_astats(text);
    (!values.is_empty()).then(|| shape(&rebin(&values, BUCKETS)))
}

/// The envelope as sent for a preview edge of `edge` px: at most one bucket per pixel, each the
/// loudest of the buckets it covers, so short peaks survive.
pub fn fit(peaks: &[u8], edge: u32) -> Vec<u8> {
    let n = peaks.len();
    let target = n.min(edge.max(1) as usize);
    if target == n {
        return peaks.to_vec();
    }
    (0..target)
        .map(|i| {
            let start = i * n / target;
            let end = ((i + 1) * n / target).max(start + 1);
            peaks[start..end].iter().copied().max().unwrap_or(0)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_caps_buckets_at_the_preview_edge() {
        let peaks: Vec<u8> = (0..=255).collect();
        assert_eq!(fit(&peaks, 256), peaks);
        assert_eq!(fit(&peaks, 2048), peaks, "never more than measured");
        let small = fit(&peaks, 64);
        assert_eq!(small.len(), 64);
        assert_eq!((small[0], small[63]), (3, 255), "each bucket keeps its loudest part");
        let mut spike = vec![10u8; 256];
        spike[130] = 250;
        assert_eq!(fit(&spike, 100).iter().copied().max(), Some(250));
        assert_eq!(fit(&peaks, 100).len(), 100);
    }

    #[test]
    fn rebin_down_and_up() {
        let v: Vec<f64> = (0..512).map(|i| (i / 2) as f64).collect();
        let r = rebin(&v, 256);
        assert_eq!(r.len(), 256);
        assert_eq!(r[10], 10.0);
        let up = rebin(&[1.0, 3.0], 4);
        assert_eq!(up, vec![1.0, 1.0, 3.0, 3.0]);
        assert_eq!(rebin(&[2.0], 256).len(), 256);
    }

    #[test]
    fn shape_normalises_and_keeps_silence() {
        let mut powers = vec![0.25; 256];
        powers[0] = 0.0;
        powers[1] = 0.0001 * 0.0001;
        powers[2] = 0.0625;
        powers[255] = 1.0;
        let s = shape(&powers);
        assert_eq!(s[0], 0);
        assert_eq!(s[1], 0, "below −60 dBFS is silence");
        assert_eq!(s[100], 255, "98th percentile is full height; a lone spike does not flatten the rest");
        assert_eq!(s[255], 255);
        assert!(s[2] > 100 && s[2] < 255, "half the RMS is lifted by the 0.75 power: {}", s[2]);
        assert_eq!(shape(&[0.0; 256]), vec![0; 256]);
    }

    #[test]
    fn astats_lines() {
        let text = "frame:0    pts:0       pts_time:0\nlavfi.astats.Overall.Peak_level=-8.69\n\
                    lavfi.astats.Overall.RMS_level=-20.000000\nframe:1\nlavfi.astats.Overall.RMS_level=-inf\n";
        let v = parse_astats(text);
        assert_eq!(v.len(), 2);
        assert!((v[0] - 0.01).abs() < 1e-9);
        assert_eq!(v[1], 0.0);
        let env = from_astats(text).unwrap();
        assert_eq!(env.len(), 256);
        assert_eq!(env[0], 255);
        assert_eq!(env[255], 0);
        assert!(from_astats("garbage").is_none());
    }

    #[test]
    fn gaps_interpolate() {
        let mut p = vec![Some(1.0); 8];
        p[3] = None;
        p[0] = None;
        p[2] = Some(0.0);
        p[4] = Some(1.0);
        let filled = fill_gaps(&p).unwrap();
        assert_eq!(filled[0], 1.0);
        assert_eq!(filled[3], 0.5);
        assert!(fill_gaps(&[None, None, Some(1.0)]).is_none());
    }
}
