//! The tile preview: one upright frame, RGBA, its long edge the `__preview_px` the session asked
//! for (area-averaged by ffmpeg's scaler from the decoded frame). Nothing is decoded when the
//! session has no viewer.
//!
//! The frame is the keyframe nearest 10% of the duration, decoded alone: seeking accurately
//! decodes every frame from the previous keyframe, which on a long-GOP 1080p HEVC file costs 40
//! times the CPU of the keyframe alone. A frame that is nearly black (a fade-in, a title card)
//! is replaced by a later keyframe, at most twice.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use lighter_plugin_sdk::{CodecError, Preview};

use crate::SourceKind;
use crate::ffmpeg::{self, GIB, Job};
use crate::probe::{MediaInfo, VideoProps};

/// Decoder and filter threads: one frame needs no more, and encodes running beside it keep the
/// cores. Never more than the job's budget.
const MAX_THREADS: usize = 2;
/// Where to look, as fractions of the duration; later ones only when earlier frames are dark.
const POSITIONS: [f64; 3] = [0.10, 0.33, 0.60];
/// Mean Rec. 709 luma (0-255) under which a frame reads as black on a tile.
const DARK_LUMA: f64 = 16.0;
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seek {
    /// Decode only the keyframe at or before the position.
    Keyframe,
    /// Decode up to the exact position: for files whose demuxer marks no keyframes.
    Exact,
}

/// Sends a preview whose long edge is at most `edge` to the sink, decoding on at most
/// `threads` threads. Failures cost only the preview; cancellation propagates.
pub(crate) fn emit(
    path: &Path,
    kind: SourceKind,
    info: &MediaInfo,
    job: &Job<'_>,
    edge: u32,
    threads: usize,
) -> Result<(), CodecError> {
    let Some(stream) = info.primary_video() else { return Ok(()) };
    let Some(props) = stream.video.as_ref() else { return Ok(()) };
    let (width, height) = fit(props.display_size(), edge);
    let threads = threads.clamp(1, MAX_THREADS);
    let duration = info.duration_secs().unwrap_or(0.0);
    let chains = chains(props, width, height);
    let memory = (GIB + 64 * u64::from(props.width) * u64::from(props.height)).clamp(2 * GIB, 8 * GIB);
    let grab = |at: f64, seek: Seek| -> Result<Option<Vec<u8>>, CodecError> {
        for chain in &chains {
            let args = command(path, kind, stream.index, at, seek, chain, threads);
            let Some(pixels) = ffmpeg::run_capture(args, path, job, TIMEOUT, memory)? else { continue };
            if pixels.len() == (width as usize) * (height as usize) * 4 {
                return Ok(Some(pixels));
            }
            tracing::debug!("preview frame has {} bytes, expected {width}×{height} RGBA", pixels.len());
        }
        Ok(None)
    };

    let mut best: Option<(f64, Vec<u8>)> = None;
    for fraction in POSITIONS {
        let at = position(duration, fraction);
        let Some(pixels) = grab(at, Seek::Keyframe)? else {
            // No keyframe to land on: one exact seek and done.
            if best.is_none() {
                best = grab(at, Seek::Exact)?.map(|p| (mean_luma(&p), p));
            }
            break;
        };
        let luma = mean_luma(&pixels);
        if best.as_ref().is_none_or(|(l, _)| luma > *l) {
            best = Some((luma, pixels));
        }
        if luma >= DARK_LUMA || duration <= 0.0 {
            break;
        }
    }
    if let Some((_, pixels)) = best {
        job.preview(Preview::Rgba { width, height, pixels: &pixels });
    }
    Ok(())
}

/// Filter chains to try in order. PQ and HLG are tone-mapped so the tile shows the scene rather
/// than flat, dim code values; the plain chain is the fallback when that fails.
fn chains(props: &VideoProps, width: u32, height: u32) -> Vec<String> {
    let plain = format!("scale={width}:{height}:flags=area,setsar=1,format=rgba");
    if !props.color.is_hdr() {
        return vec![plain];
    }
    let tonemap = format!(
        "scale={width}:{height}:flags=area,zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,\
         tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=pc,setsar=1,format=rgba"
    );
    vec![tonemap, plain]
}

/// Seconds into the media, kept half a second clear of the end.
fn position(duration: f64, fraction: f64) -> f64 {
    if duration > 0.0 { (duration * fraction).min((duration - 0.5).max(0.0)) } else { 0.0 }
}

/// Long edge at most `edge` (never upscaled), aspect kept, at least 1 px.
fn fit((w, h): (u32, u32), edge: u32) -> (u32, u32) {
    let (w, h) = (f64::from(w.max(1)), f64::from(h.max(1)));
    let scale = f64::from(edge.max(1)) / w.max(h);
    let scale = scale.min(1.0);
    (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1))
}

fn mean_luma(rgba: &[u8]) -> f64 {
    let pixels = rgba.len() / 4;
    if pixels == 0 {
        return 0.0;
    }
    let sum: u64 =
        rgba.chunks_exact(4).map(|p| 2126 * u64::from(p[0]) + 7152 * u64::from(p[1]) + 722 * u64::from(p[2])).sum();
    sum as f64 / 10_000.0 / pixels as f64
}

fn command(
    path: &Path,
    kind: SourceKind,
    stream: u32,
    at: f64,
    seek: Seek,
    chain: &str,
    threads: usize,
) -> Vec<OsString> {
    let threads = threads.to_string();
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-nostats", "-v", "error"].map(OsString::from).to_vec();
    args.extend(["-filter_threads", &threads, "-threads", &threads].map(OsString::from));
    if seek == Seek::Keyframe {
        args.extend(["-noaccurate_seek", "-skip_frame:v", "nokey"].map(OsString::from));
    }
    if at > 0.0 {
        args.extend(["-ss".into(), format!("{at:.3}").into()]);
    }
    args.extend(["-f".into(), kind.demuxer().into(), "-i".into(), ffmpeg::input_arg(path)]);
    args.extend([
        "-map".into(),
        format!("0:{stream}").into(),
        "-frames:v".into(),
        "1".into(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-vf".into(),
        chain.into(),
        "-f".into(),
        "rawvideo".into(),
        "-".into(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_long_edge() {
        assert_eq!(fit((1920, 1080), 256), (256, 144));
        assert_eq!(fit((1080, 1920), 256), (144, 256));
        assert_eq!(fit((1920, 1080), 1024), (1024, 576));
        assert_eq!(fit((1920, 1080), 2048), (1920, 1080), "never upscaled");
        assert_eq!(fit((100, 50), 256), (100, 50));
        assert_eq!(fit((10_000, 1), 256), (256, 1));
        assert_eq!(fit((0, 0), 256), (1, 1));
    }

    #[test]
    fn positions_stay_inside_the_media() {
        assert_eq!(position(100.0, 0.1), 10.0);
        assert_eq!(position(2.0, 0.6), 1.2);
        assert_eq!(position(1.0, 0.6), 0.5);
        assert_eq!(position(0.3, 0.1), 0.0);
        assert_eq!(position(0.0, 0.33), 0.0);
    }

    #[test]
    fn luma() {
        assert_eq!(mean_luma(&[0, 0, 0, 255].repeat(4)), 0.0);
        assert!((mean_luma(&[255, 255, 255, 255].repeat(4)) - 255.0).abs() < 1e-9);
        let half = [[0u8, 0, 0, 255], [255, 255, 255, 255]].concat();
        assert!((mean_luma(&half) - 127.5).abs() < 1e-9);
        assert_eq!(mean_luma(&[]), 0.0);
    }

    #[test]
    fn keyframe_seek_precedes_the_input() {
        let args = command(Path::new("/media/a.mp4"), SourceKind::Mp4, 3, 12.5, Seek::Keyframe, "null", 1);
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let input = args.iter().position(|a| a == "-i").unwrap();
        for flag in ["-noaccurate_seek", "-skip_frame:v", "-ss", "-threads", "-filter_threads"] {
            assert!(args.iter().position(|a| a == flag).unwrap() < input, "{flag}");
        }
        assert!(args.contains(&"0:3".to_owned()) && args.contains(&"12.500".to_owned()));
        assert!(
            args.windows(2).any(|w| w == ["-threads", "1"]) && args.windows(2).any(|w| w == ["-filter_threads", "1"])
        );
        let exact = command(Path::new("/media/a.mp4"), SourceKind::Mp4, 3, 0.0, Seek::Exact, "null", 2);
        assert!(!exact.iter().any(|a| a == "-noaccurate_seek" || a == "-ss"));
    }
}
