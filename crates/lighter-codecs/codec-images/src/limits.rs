//! Safety limits applied before any pixel buffer is allocated.

use lighter_plugin_sdk::CodecError;

/// Longest accepted side, in pixels.
pub(crate) const MAX_SIDE: u32 = 30_000;
/// Largest accepted image, in pixels (268 MP).
pub(crate) const MAX_PIXELS: u64 = 268_000_000;
/// Largest input read into memory.
pub(crate) const MAX_INPUT_BYTES: u64 = 1 << 30;
/// Decoded pixel memory across all frames of an animation (RGBA8).
pub(crate) const MAX_ANIMATION_BYTES: u64 = 1 << 30;
/// Most frames decoded from one animation.
pub(crate) const MAX_FRAMES: usize = 10_000;
/// Allocation budget handed to decoders for one image.
pub(crate) const MAX_DECODE_BYTES: usize = 2 << 30;
/// Working-set budget of one job; worker processes run under a 2 GiB job limit.
pub(crate) const MAX_WORKING_BYTES: u64 = 1_800 << 20;

/// Rejects images whose dimensions exceed the limits or are empty.
pub(crate) fn check_dimensions(width: u32, height: u32) -> Result<(), CodecError> {
    if width == 0 || height == 0 {
        return Err(CodecError::Corrupt(format!("image has an empty dimension ({width}×{height})")));
    }
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(CodecError::LimitExceeded(format!(
            "image is {width}×{height} px; the limit is {MAX_SIDE} px per side"
        )));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_PIXELS {
        return Err(CodecError::LimitExceeded(format!(
            "image has {:.1} MP; the limit is {} MP",
            pixels as f64 / 1e6,
            MAX_PIXELS / 1_000_000
        )));
    }
    Ok(())
}

/// Rejects animations whose decoded frames would not fit the memory budget.
pub(crate) fn check_animation(width: u32, height: u32, frames: usize) -> Result<(), CodecError> {
    check_dimensions(width, height)?;
    if frames > MAX_FRAMES {
        return Err(CodecError::LimitExceeded(format!("animation has {frames} frames; the limit is {MAX_FRAMES}")));
    }
    let bytes = u64::from(width) * u64::from(height) * 4 * frames as u64;
    if bytes > MAX_ANIMATION_BYTES {
        return Err(CodecError::LimitExceeded(format!(
            "animation needs {} MB of decoded frames; the limit is {} MB",
            bytes / 1_000_000,
            MAX_ANIMATION_BYTES / 1_000_000
        )));
    }
    Ok(())
}

/// Rejects a frame count beyond the limit.
pub(crate) fn check_frame_count(frames: usize) -> Result<(), CodecError> {
    if frames > MAX_FRAMES {
        return Err(CodecError::LimitExceeded(format!("animation has more than {MAX_FRAMES} frames")));
    }
    Ok(())
}

/// Rejects jobs whose estimated working set (`bytes_per_pixel` across all buffers the chosen
/// path holds at once) would not fit the memory budget.
pub(crate) fn check_memory(width: u32, height: u32, bytes_per_pixel: u64) -> Result<(), CodecError> {
    let need = u64::from(width) * u64::from(height) * bytes_per_pixel;
    if need > MAX_WORKING_BYTES {
        return Err(CodecError::LimitExceeded(format!(
            "processing this {:.0} MP image needs about {} MB; the limit is {} MB",
            f64::from(width) * f64::from(height) / 1e6,
            need >> 20,
            MAX_WORKING_BYTES >> 20
        )));
    }
    Ok(())
}

/// Rejects re-encoding `frames` frames of `width`×`height` when the encoder's copies plus the
/// decoded frames (`bytes_per_pixel` per pixel of every frame) would not fit the budget.
pub(crate) fn check_frames_memory(
    width: u32,
    height: u32,
    frames: usize,
    bytes_per_pixel: u64,
) -> Result<(), CodecError> {
    let need = u64::from(width) * u64::from(height) * frames as u64 * bytes_per_pixel;
    if need > MAX_WORKING_BYTES {
        return Err(CodecError::LimitExceeded(format!(
            "re-encoding this {frames}-frame animation needs about {} MB; the limit is {} MB",
            need >> 20,
            MAX_WORKING_BYTES >> 20
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimension_limits() {
        assert!(check_dimensions(30_000, 8_000).is_ok());
        assert!(matches!(check_dimensions(30_001, 1), Err(CodecError::LimitExceeded(_))));
        assert!(matches!(check_dimensions(20_000, 20_000), Err(CodecError::LimitExceeded(_))));
        assert!(matches!(check_dimensions(0, 5), Err(CodecError::Corrupt(_))));
        assert!(matches!(check_animation(1000, 1000, 400), Err(CodecError::LimitExceeded(_))));
        assert!(check_animation(100, 100, 400).is_ok());
        assert!(matches!(check_frames_memory(1000, 1000, 300, 8), Err(CodecError::LimitExceeded(_))));
        assert!(check_frames_memory(100, 100, 400, 12).is_ok());
    }
}
