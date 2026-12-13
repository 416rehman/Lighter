//! Explicit GIF exports share a permissive encoder across SVG and both raster workers.
//! Only one indexed frame at a time is retained. GIF optimization uses its own
//! differencing encoder in the GPL worker.

use gif::{DisposalMethod, Encoder, Frame, Repeat};
use lighter_plugin_sdk::common::{Intensity, OutputMode};
use lighter_plugin_sdk::{CodecError, ResolvedConfig};

use crate::{
    limits, quality,
    raster::{self, Picture},
};

pub(crate) struct Export {
    pub data: Vec<u8>,
    pub score: f32,
    #[cfg(feature = "engine-native")]
    pub duration_ms: Option<u64>,
    pub notes: Vec<&'static str>,
}

fn error(err: gif::EncodingError) -> CodecError {
    CodecError::Other(format!("Could not write GIF. {err}"))
}

/// NeuQuant can map an opaque pixel to the transparent palette entry. Reserve that
/// entry for the mask and move any colliding opaque pixels to the nearest RGB entry.
fn preserve_mask(frame: &mut Frame<'_>, rgba: &[u8]) {
    let Some(mask) = frame.transparent else { return };
    let palette = frame.palette.as_deref().expect("indexed frame has a palette");
    let start = usize::from(mask) * 3;
    let key = &palette[start..start + 3];
    let nearest = palette
        .chunks_exact(3)
        .enumerate()
        .filter(|(index, _)| *index != usize::from(mask))
        .min_by_key(|(_, rgb)| rgb.iter().zip(key).map(|(&x, &y)| u32::from(x.abs_diff(y)).pow(2)).sum::<u32>())
        .map_or(mask, |(index, _)| index as u8);
    for (index, pixel) in frame.buffer.to_mut().iter_mut().zip(rgba.chunks_exact(4)) {
        if pixel[3] == 0 {
            *index = mask;
        } else if *index == mask {
            *index = nearest;
        }
    }
}

pub(crate) fn encode(
    pic: &Picture,
    config: &ResolvedConfig,
    progress: impl Fn(usize) -> Result<(), CodecError>,
) -> Result<Export, CodecError> {
    let (width, height) = (pic.width(), pic.height());
    let count = pic.frames.len();
    limits::check_animation(width, height, count)?;
    limits::check_memory(width, height, 32)?;
    limits::check_frames_memory(width, height, count, 12)?;
    let exact = config.intensity() == Intensity::Lossless;
    let overwrite = config.output_mode() == OutputMode::Overwrite;
    if exact && pic.rgba16.as_deref().is_some_and(|samples| !raster::is_8bit_exact(samples)) {
        return Err(CodecError::Unsupported("GIF needs 8-bit colors. Choose PNG to preserve higher precision.".into()));
    }
    let mut encoder = Encoder::new(Vec::new(), width as u16, height as u16, &[]).map_err(error)?;
    if pic.is_animated() && pic.loop_count != 1 {
        let repeat =
            match pic.loop_count {
                0 => Repeat::Infinite,
                plays => Repeat::Finite(u16::try_from(plays - 1).map_err(|_| {
                    CodecError::Unsupported("GIF supports up to 65,536 plays or infinite looping.".into())
                })?),
            };
        encoder.set_repeat(repeat).map_err(error)?;
    }
    let mut score = 100.0_f32;
    let mut reduced_alpha = false;
    let mut reduced_colors = false;
    let mut rounded = false;
    let mut elapsed_ms = 0_u64;
    let mut written_cs = 0_u64;
    for (i, source) in pic.frames.iter().enumerate() {
        progress(i)?;
        let mut pixels = source.rgba.clone();
        for px in pixels.pixels_mut() {
            if !matches!(px[3], 0 | 255) {
                if exact {
                    return Err(CodecError::Unsupported(
                        "GIF cannot preserve partial transparency. Choose PNG or change intensity to Balanced.".into(),
                    ));
                }
                if overwrite {
                    return Err(CodecError::Unsupported(
                        "GIF uses on/off transparency. Choose Beside to keep the original.".into(),
                    ));
                }
                reduced_alpha = true;
            }
            if px[3] < 128 {
                px.0 = [0; 4];
            } else {
                px[3] = 255;
            }
        }
        let over_palette = raster::count_colors(&pixels, 256).is_none();
        if exact && over_palette {
            return Err(CodecError::Unsupported(
                "GIF allows 256 colors per frame. Choose Balanced to reduce colors or PNG to preserve them.".into(),
            ));
        }
        reduced_colors |= over_palette;
        let mut frame = Frame::from_rgba_speed(width as u16, height as u16, pixels.as_mut(), 10);
        if over_palette {
            preserve_mask(&mut frame, pixels.as_raw());
        }
        if pic.is_animated() {
            // Convert cumulative times to avoid drift at e.g. 24 fps.
            elapsed_ms += u64::from(source.delay_ms);
            let end_cs = ((elapsed_ms + 5) / 10).max(written_cs + u64::from(source.delay_ms > 0));
            frame.delay = u16::try_from(end_cs - written_cs)
                .map_err(|_| CodecError::Unsupported("A GIF frame cannot last longer than 655.35 seconds.".into()))?;
            if end_cs * 10 != elapsed_ms {
                if exact {
                    return Err(CodecError::Unsupported(
                        "GIF uses 10 ms timing. Choose Balanced to round frame times.".into(),
                    ));
                }
                rounded = true;
            }
            written_cs = end_cs;
            frame.dispose = DisposalMethod::Background;
        }
        if (over_palette || reduced_alpha) && [0, count / 2, count - 1].contains(&i) {
            let palette = frame.palette.as_deref().expect("indexed frame has a palette");
            for (px, &index) in pixels.pixels_mut().zip(frame.buffer.iter()) {
                if Some(index) != frame.transparent {
                    let start = usize::from(index) * 3;
                    px.0[..3].copy_from_slice(&palette[start..start + 3]);
                }
            }
            score = score.min(quality::ssimulacra2_threads(&source.rgba, &pixels, config.thread_budget()));
        }
        encoder.write_frame(&frame).map_err(error)?;
    }
    let data = encoder.into_inner().map_err(error)?;
    let mut notes = Vec::new();
    if reduced_colors {
        notes.push("Reduced colors to fit the GIF palette.");
    }
    if reduced_alpha {
        notes.push("GIF made pixels below 50% opacity transparent and the rest opaque.");
    }
    if rounded {
        notes.push("Rounded GIF frame times to 10 ms.");
    }
    Ok(Export {
        data,
        score,
        #[cfg(feature = "engine-native")]
        duration_ms: (written_cs > 0).then_some(written_cs * 10),
        notes,
    })
}
