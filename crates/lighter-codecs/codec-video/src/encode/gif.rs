//! GIF uses two short FFmpeg runs. A single graph that feeds a whole-clip palette back
//! into paletteuse can queue every decoded frame while it waits for the final palette.

use std::ffi::OsString;
use std::fs;

use lighter_plugin_sdk::CodecError;
use lighter_plugin_sdk::resize::Request;

use super::{Ctx, Produced, file_len, over_target};
use crate::{ffmpeg, gate, plan};

const MAX_DURATION_US: u64 = 600_000_000;
const MAX_GIF_FRAMES_BALANCED: u64 = 600;
const MAX_GIF_FRAMES_AGGRESSIVE: u64 = 375;

/// GIF records delays in hundredths of a second. Distribute whole frames across the
/// requested interval and give the last frame its own delay to avoid drift at the loop.
struct Timing {
    duration_us: u64,
    ticks: u64,
    frames: u64,
}

impl Timing {
    fn new(duration_us: Option<u64>, fps: Option<f64>, aggressive: bool) -> Result<Self, CodecError> {
        let Some(us) = duration_us.filter(|&d| d > 0) else {
            return Err(CodecError::Unsupported("GIF export needs a known video duration.".into()));
        };
        if us > MAX_DURATION_US {
            return Err(CodecError::LimitExceeded("Use Trim to select 10 minutes or less for a GIF.".into()));
        }
        let ticks = (us + 5000) / 10_000;
        let step = if aggressive { 8 } else { 5 }; // 12.5 or 20 fps up to 30 s
        let cap = if aggressive { MAX_GIF_FRAMES_AGGRESSIVE } else { MAX_GIF_FRAMES_BALANCED };
        let max_frames = (ticks / step).min(cap);
        if max_frames < 2 {
            return Err(CodecError::Unsupported("Select a longer clip for an animated GIF.".into()));
        }
        let frames = fps.map_or(max_frames, |rate| ((rate * ticks as f64 / 100.0).round() as u64).clamp(2, max_frames));
        Ok(Self { duration_us: us, ticks, frames })
    }

    fn last_delay(&self) -> u64 {
        self.ticks - ((self.frames - 1) * self.ticks + self.frames / 2) / self.frames
    }
}

fn fit((w, h): (u32, u32), edge: u32) -> (u32, u32) {
    let ratio = (f64::from(edge) / f64::from(w.max(h))).min(1.0);
    let side = |n| ((f64::from(n) * ratio).round() as u32).max(1);
    (side(w), side(h))
}

impl Ctx<'_> {
    pub(super) fn animated_gif(&self) -> Result<Produced, CodecError> {
        let (index, video) = self
            .info
            .primary_video()
            .and_then(|stream| Some((stream.index, stream.video.as_ref()?)))
            .ok_or_else(|| CodecError::Unsupported("GIF needs a video track.".into()))?;
        if video.dovi_profile == Some(5) {
            return Err(CodecError::Unsupported(
                "Dolby Vision profile 5 requires stream copy and cannot become a GIF.".into(),
            ));
        }
        let aggressive = self.settings.thorough();
        let timing = Timing::new(self.info.duration_us, video.fps(), aggressive)?;
        let original = video.display_size();
        let resize = self.settings.resize;
        let plan = crate::gif_plan(original, self.settings.intensity, resize);
        let mut size = plan.size;
        if size.0.max(size.1) > crate::probe::MAX_DIMENSION {
            return Err(CodecError::LimitExceeded("Choose a GIF size up to 16384 px per side.".into()));
        }
        let crop = if plan.crop { format!("{},", plan::crop_filter(video, size, true)) } else { String::new() };
        let palette = self.scratch.join("lighter-gif-palette.png");
        let path = self.output_path("gif");
        let _cpu = gate::software().acquire(self.job)?;
        let mut args = plan::base_args();
        let threads = self.settings.threads.clamp(1, 2).to_string();
        args.extend(
            ["-filter_threads", &threads, "-filter_complex_threads", "1", "-threads", &threads].map(OsString::from),
        );
        // Accurate input seeking decodes from the preceding keyframe. Bound the demuxer
        // itself so the palette only sees the requested interval, including on long inputs.
        if let Some(trim) = self.trim {
            args.extend(["-ss".into(), format!("{}us", trim.start_us).into()]);
        }
        let duration = format!("{}us", timing.duration_us);
        args.extend(["-t", &duration, "-f", self.kind.demuxer(), "-i"].map(OsString::from));
        args.push(ffmpeg::input_arg(self.source));
        let filter = |(w, h)| {
            format!(
                "[0:{index}]fps={}/{}:start_time=0,{crop}scale={w}:{h}:flags=lanczos,setsar=1",
                timing.frames * 100,
                timing.ticks
            )
        };
        args.extend(["-progress", "pipe:1", "-stats_period", "0.5"].map(OsString::from));
        let common = ["-an", "-sn", "-dn", "-map_metadata", "-1", "-map_chapters", "-1", "-threads", "1"];
        let (prepare, render) = self.rest().split(0.35);
        let mut first = args.clone();
        // Send the decoded frames to a null output for progress while palettegen collects
        // colors. Only a 16x16 palette is written to scratch.
        let graph = format!("{},split[clock][pixels];[pixels]palettegen=stats_mode=diff[palette]", filter(size));
        first.extend(
            ["-filter_complex", &graph, "-map", "[clock]", "-threads", "1", "-f", "null", "-", "-map", "[palette]"]
                .map(OsString::from),
        );
        first.extend(common.map(OsString::from));
        first.extend(["-frames:v", "1", "-c:v", "png", "-f", "image2pipe"].map(OsString::from));
        first.push(ffmpeg::input_arg(&palette));
        self.run(first, None, vec![self.source.to_owned()], prepare, None, None)?;
        self.job.check()?;
        args.extend(["-threads", "1", "-f", "png_pipe", "-i"].map(OsString::from));
        args.push(ffmpeg::input_arg(&palette));
        let encode = |dimensions, span| {
            let mut pass = args.clone();
            let graph = format!(
                "{}[video];[video][1:v]paletteuse=dither=sierra2_4a:diff_mode=rectangle[out]",
                filter(dimensions)
            );
            pass.extend(["-filter_complex", &graph, "-map", "[out]"].map(OsString::from));
            pass.extend(common.map(OsString::from));
            let frames = timing.frames.to_string();
            let delay = timing.last_delay().to_string();
            pass.extend(
                ["-c:v", "gif", "-loop", "0", "-frames:v", &frames, "-final_delay", &delay, "-f", "gif"]
                    .map(OsString::from),
            );
            pass.push(ffmpeg::input_arg(&path));
            self.run(pass, None, vec![self.source.to_owned(), palette.clone()], span, None, None)?;
            file_len(&path)
        };
        let (initial, retry) = if self.settings.target_bytes.is_some() { render.split(0.7) } else { (render, render) };
        let mut written = encode(size, initial)?;
        let mut notes = vec!["Silent looping GIF".into()];
        if let Some(target) = self.settings.target_bytes.filter(|&n| n < written) {
            // Shrink area, preserving the same palette, interval and timing. Limit the
            // extra work to one attempt and keep a legible minimum size.
            let edge = size.0.max(size.1);
            let next = (f64::from(edge) * (target as f64 / written as f64).sqrt() * 0.9).round() as u32;
            if resize == Request::Off && next.max(96) < edge {
                size = fit(original, next.max(96));
                written = encode(size, retry)?;
                notes.push(format!("Resized to {} × {} for the size target", size.0, size.1));
            }
            if written > target {
                notes.push(over_target(written, target));
            }
        }
        let _ = fs::remove_file(palette);
        Ok(Produced { path, extension: "gif".into(), notes, size: Some(size) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_preserve_shape_and_small_sources() {
        assert_eq!(fit((1080, 1920), 640), (360, 640));
        assert_eq!(fit((1280, 720), 480), (480, 270));
        assert_eq!(fit((159, 101), 640), (159, 101));
    }

    #[test]
    fn gif_delays_keep_the_selected_duration_and_cap_frame_count() {
        let balanced = Timing::new(Some(30_000_000), Some(60.0), false).unwrap();
        assert_eq!((balanced.frames, balanced.last_delay()), (600, 5));
        let compact = Timing::new(Some(30_000_000), None, true).unwrap();
        assert_eq!((compact.frames, compact.last_delay()), (375, 8));
        let slow = Timing::new(Some(1_000_000), Some(6.0), false).unwrap();
        assert_eq!((slow.frames, slow.last_delay()), (6, 17));
        let capped = Timing::new(Some(60_000_000), None, false).unwrap();
        assert_eq!(capped.frames, MAX_GIF_FRAMES_BALANCED);
        assert!(Timing::new(Some(600_000_001), None, false).is_err());
        assert!(Timing::new(None, None, false).is_err());
    }
}
