//! Target-size convergence (`MAX SIZE`).
//!
//! 1. One pass at the intensity preset.
//! 2. If it is larger than the target: at most 4 bisection steps over `__quality` between 0
//!    and the preset's quality, accepting a candidate only if its SSIMULACRA2 is ≥ 65.
//! 3. Still too large at the floor: one pass at the lowest acceptable quality with
//!    `__scale = sqrt(target / current)`.
//!
//! The best-quality candidate that fits wins. If none fits, the smallest acceptable candidate is
//! kept with the note `target not reachable`; a downscaled result always carries the note
//! `downscaled to N%`. The pipeline's zero-regression check discards a result that is not smaller
//! than the input.

use lighter_plugin_sdk::common::{Intensity, SSIMULACRA2_FLOOR, reserved};
use lighter_plugin_sdk::{CodecError, OutputData, OutputMeta, ParamValue, ResolvedConfig};

/// Bisection steps after the first pass (at most four).
pub const MAX_SEARCH_STEPS: u32 = 4;
/// Note attached when no candidate fits.
pub const NOTE_UNREACHABLE: &str = "target not reachable";

/// The quality the bisection starts below, per intensity preset (on the codecs' shared 0-100
/// `__quality` scale).
pub fn preset_quality(intensity: Intensity) -> f64 {
    match intensity {
        Intensity::Lossless => 100.0,
        Intensity::Balanced => 90.0,
        Intensity::Aggressive => 75.0,
    }
}

/// The chosen output.
#[derive(Debug)]
pub struct SolveOutcome {
    pub output: OutputMeta,
    pub len: u64,
    /// Encodes run, including the first pass.
    pub passes: u32,
    /// True when `len <= target`.
    pub reached: bool,
}

struct Candidate {
    meta: OutputMeta,
    len: u64,
    quality: f64,
}

fn discard(meta: OutputMeta) {
    if let OutputData::File(p) = meta.data {
        let _ = std::fs::remove_file(p);
    }
}

fn acceptable(meta: &OutputMeta) -> bool {
    meta.ssimulacra2.is_none_or(|s| s >= SSIMULACRA2_FLOOR)
}

fn measured(meta: OutputMeta, quality: f64) -> Result<Candidate, CodecError> {
    let len = meta.len().map_err(|e| CodecError::Io(format!("cannot read the codec's output: {e}")))?;
    Ok(Candidate { meta, len, quality })
}

/// Runs the solver. `encode` compresses with the given config; `searchable` says whether the
/// codec honours `__quality`/`__scale` (otherwise only the first pass runs).
pub fn solve(
    target: u64,
    base: &ResolvedConfig,
    searchable: bool,
    is_cancelled: &dyn Fn() -> bool,
    encode: &mut dyn FnMut(&ResolvedConfig) -> Result<OutputMeta, CodecError>,
) -> Result<SolveOutcome, CodecError> {
    let hi_q = base.quality_override().unwrap_or_else(|| preset_quality(base.intensity()));
    let first = measured(encode(base)?, hi_q)?;
    let mut passes = 1;
    if first.len <= target || !searchable {
        return Ok(finish(first, None, target, passes));
    }

    // `fit`: best quality that fits. `smallest`: smallest acceptable output overall.
    let mut fit: Option<Candidate> = None;
    let mut smallest = first;
    let mut floor_q = hi_q;
    let (mut lo, mut hi) = (0.0f64, hi_q);
    for _ in 0..MAX_SEARCH_STEPS {
        if is_cancelled() {
            discard(smallest.meta);
            if let Some(f) = fit {
                discard(f.meta);
            }
            return Err(CodecError::Cancelled);
        }
        let q = ((lo + hi) / 2.0).round();
        if q <= lo || q >= hi {
            break;
        }
        let cfg = base.clone().with(reserved::QUALITY, ParamValue::Number(q));
        let cand = match encode(&cfg).and_then(|m| measured(m, q)) {
            Ok(c) => c,
            Err(CodecError::Cancelled) => {
                discard(smallest.meta);
                if let Some(f) = fit {
                    discard(f.meta);
                }
                return Err(CodecError::Cancelled);
            }
            Err(e) => {
                tracing::debug!(error = %e, quality = q, "solver pass failed; keeping the best so far");
                break;
            }
        };
        passes += 1;
        if !acceptable(&cand.meta) {
            lo = q;
            discard(cand.meta);
            continue;
        }
        floor_q = floor_q.min(q);
        if cand.len <= target {
            lo = q;
            match &fit {
                Some(f) if f.quality >= cand.quality => discard(cand.meta),
                _ => {
                    if let Some(old) = fit.replace(cand) {
                        discard(old.meta);
                    }
                }
            }
        } else {
            hi = q;
            if cand.len < smallest.len {
                discard(std::mem::replace(&mut smallest, cand).meta);
            } else {
                discard(cand.meta);
            }
        }
    }
    if let Some(f) = fit {
        discard(smallest.meta);
        return Ok(finish(f, None, target, passes));
    }

    if is_cancelled() {
        discard(smallest.meta);
        return Err(CodecError::Cancelled);
    }
    // An explicit pixel edit takes precedence over the last-resort automatic downscale.
    if matches!(base.get("resize"), Some(ParamValue::Enum(1..=3))) {
        return Ok(finish(smallest, None, target, passes));
    }
    let scale = (target as f64 / smallest.len as f64).sqrt().clamp(0.01, 0.999);
    let cfg = base
        .clone()
        .with(reserved::QUALITY, ParamValue::Number(floor_q))
        .with(reserved::SCALE, ParamValue::Number(scale));
    match encode(&cfg).and_then(|m| measured(m, floor_q)) {
        Ok(scaled) => {
            passes += 1;
            if scaled.len <= target || scaled.len < smallest.len {
                // Whether or not it reached the target, a smaller picture is something to say.
                let note = format!("downscaled to {:.0}%", (scale * 100.0).floor().min(99.0));
                discard(smallest.meta);
                return Ok(finish(scaled, Some(note), target, passes));
            }
            discard(scaled.meta);
        }
        Err(CodecError::Cancelled) => {
            discard(smallest.meta);
            return Err(CodecError::Cancelled);
        }
        Err(e) => tracing::debug!(error = %e, "downscale pass failed; keeping the smallest output"),
    }
    Ok(finish(smallest, None, target, passes))
}

fn finish(mut c: Candidate, note: Option<String>, target: u64, passes: u32) -> SolveOutcome {
    let reached = c.len <= target;
    if let Some(n) = note {
        c.meta.notes.push(n);
    }
    if !reached && !c.meta.notes.iter().any(|n| n == NOTE_UNREACHABLE) {
        c.meta.notes.push(NOTE_UNREACHABLE.to_owned());
    }
    SolveOutcome { len: c.len, output: c.meta, passes, reached }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A codec whose size grows with quality and scale, and whose score falls with quality.
    struct Tunable {
        bytes_at_100: f64,
        floor_quality: f64,
        calls: Vec<(f64, f64)>,
    }

    impl Tunable {
        fn encode(&mut self, cfg: &ResolvedConfig) -> Result<OutputMeta, CodecError> {
            let q = cfg.quality_override().unwrap_or(90.0);
            let s = cfg.scale_override().unwrap_or(1.0);
            self.calls.push((q, s));
            let len = (self.bytes_at_100 * (0.1 + 0.9 * q / 100.0) * s * s) as usize;
            // Linear score: 100 at q=100, 65 at q = floor_quality.
            let score = 65.0 + (q - self.floor_quality) * 35.0 / (100.0 - self.floor_quality);
            Ok(OutputMeta::bytes(vec![0; len.max(1)], "jpg").with_ssimulacra2(score as f32))
        }
    }

    fn run(t: &mut Tunable, target: u64) -> SolveOutcome {
        let base = ResolvedConfig::new();
        solve(target, &base, true, &|| false, &mut |c| t.encode(c)).unwrap()
    }

    #[test]
    fn first_pass_that_fits_is_kept() {
        let mut t = Tunable { bytes_at_100: 1_000_000.0, floor_quality: 40.0, calls: vec![] };
        let out = run(&mut t, 2_000_000);
        assert_eq!(out.passes, 1);
        assert!(out.reached);
    }

    #[test]
    fn bisection_converges_within_bounds_and_respects_the_floor() {
        let mut t = Tunable { bytes_at_100: 1_000_000.0, floor_quality: 40.0, calls: vec![] };
        // q=90 → 910k. Target 600k needs q ≤ ~55.5.
        let out = run(&mut t, 600_000);
        assert!(out.reached, "{:?}", t.calls);
        assert!(out.len <= 600_000);
        assert!(out.passes <= 1 + MAX_SEARCH_STEPS);
        assert!(out.output.ssimulacra2.unwrap() >= SSIMULACRA2_FLOOR);
        assert!(t.calls.iter().all(|(_, s)| *s == 1.0), "no downscale needed");
        // Best quality that fits, not merely any: within one bisection step of the boundary.
        let chosen_q = t
            .calls
            .iter()
            .filter(|(q, _)| (0.1 + 0.9 * q / 100.0) * 1_000_000.0 <= 600_000.0)
            .map(|c| c.0)
            .fold(0.0, f64::max);
        assert!(chosen_q >= 45.0, "{:?}", t.calls);
    }

    #[test]
    fn falls_back_to_downscale_at_the_floor() {
        let mut t = Tunable { bytes_at_100: 1_000_000.0, floor_quality: 70.0, calls: vec![] };
        // At the floor (q≥70) size ≥ 730k; target 300k needs downscaling.
        let out = run(&mut t, 300_000);
        assert!(out.reached, "{:?}", t.calls);
        let (q, s) = *t.calls.last().unwrap();
        assert!(s < 1.0 && q >= 70.0, "{:?}", t.calls);
        assert!(out.output.notes.iter().any(|n| n.starts_with("downscaled")));
        assert!(out.passes <= 2 + MAX_SEARCH_STEPS);
    }

    #[test]
    fn unreachable_target_keeps_smallest_with_note() {
        let mut t = Tunable { bytes_at_100: 1_000_000.0, floor_quality: 70.0, calls: vec![] };
        let out = run(&mut t, 1);
        assert!(!out.reached);
        assert!(out.output.notes.iter().any(|n| n == NOTE_UNREACHABLE));
        assert!(
            out.output.notes.iter().any(|n| n.starts_with("downscaled")),
            "a downscaled result says so even when it misses the target: {:?}",
            out.output.notes
        );
        let min_seen =
            t.calls.iter().map(|(q, s)| (1_000_000.0 * (0.1 + 0.9 * q / 100.0) * s * s) as u64).min().unwrap();
        assert_eq!(out.len, min_seen.max(1));
    }

    #[test]
    fn non_searchable_codecs_get_one_pass() {
        let mut t = Tunable { bytes_at_100: 1_000_000.0, floor_quality: 40.0, calls: vec![] };
        let base = ResolvedConfig::new();
        let out = solve(10, &base, false, &|| false, &mut |c| t.encode(c)).unwrap();
        assert_eq!(out.passes, 1);
        assert!(!out.reached);
        assert_eq!(out.output.notes, vec![NOTE_UNREACHABLE.to_owned()]);
    }

    #[test]
    fn cancellation_and_errors() {
        let mut t = Tunable { bytes_at_100: 1_000_000.0, floor_quality: 40.0, calls: vec![] };
        let base = ResolvedConfig::new();
        let err = solve(10, &base, true, &|| true, &mut |c| t.encode(c)).unwrap_err();
        assert_eq!(err, CodecError::Cancelled);
        let mut n = 0;
        let out = solve(10, &base, true, &|| false, &mut |_| {
            n += 1;
            if n == 1 {
                Ok(OutputMeta::bytes(vec![0; 100], "x"))
            } else {
                Err(CodecError::Unsupported("no quality knob".into()))
            }
        })
        .unwrap();
        assert_eq!(out.len, 100, "keeps the first pass when a search pass fails");
    }
}
