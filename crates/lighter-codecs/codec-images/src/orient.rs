//! EXIF orientation (1-8) applied to pixel buffers.

use image::RgbaImage;

/// Output size after applying `orientation` to a `width`×`height` image.
pub(crate) fn oriented_size(width: u32, height: u32, orientation: u8) -> (u32, u32) {
    if matches!(orientation, 5..=8) { (height, width) } else { (width, height) }
}

/// Rotates/mirrors `pixels` (row-major, `C` samples of type `T` per pixel) from stored orientation
/// to display orientation.
pub(crate) fn apply<T: Copy + Default, const C: usize>(
    pixels: &[T],
    width: u32,
    height: u32,
    orientation: u8,
) -> (Vec<T>, u32, u32) {
    let (w, h) = (width as usize, height as usize);
    if !(2..=8).contains(&orientation) {
        return (pixels.to_vec(), width, height);
    }
    let (ow, oh) = oriented_size(width, height, orientation);
    let (ow_us, oh_us) = (ow as usize, oh as usize);
    let mut out = vec![T::default(); pixels.len()];
    for oy in 0..oh_us {
        let row = &mut out[oy * ow_us * C..(oy + 1) * ow_us * C];
        for ox in 0..ow_us {
            // Source pixel that lands at (ox, oy) for each EXIF orientation.
            let (sx, sy) = match orientation {
                2 => (w - 1 - ox, oy),
                3 => (w - 1 - ox, h - 1 - oy),
                4 => (ox, h - 1 - oy),
                5 => (oy, ox),
                6 => (oy, h - 1 - ox),
                7 => (w - 1 - oy, h - 1 - ox),
                _ => (w - 1 - oy, ox),
            };
            let src = (sy * w + sx) * C;
            row[ox * C..ox * C + C].copy_from_slice(&pixels[src..src + C]);
        }
    }
    (out, ow, oh)
}

/// [`apply`] for an RGBA8 image.
pub(crate) fn apply_rgba(img: &RgbaImage, orientation: u8) -> RgbaImage {
    if !(2..=8).contains(&orientation) {
        return img.clone();
    }
    let (data, w, h) = apply::<u8, 4>(img.as_raw(), img.width(), img.height(), orientation);
    RgbaImage::from_raw(w, h, data).expect("oriented buffer has the right size")
}

/// Combines a HEIF `irot` (counter-clockwise quarter turns) and `imir` (axis) into the EXIF
/// orientation that displays the image correctly. HEIF applies mirroring after rotation.
pub(crate) fn from_heif(rotation_ccw_quarters: u8, mirror_axis: Option<u8>) -> u8 {
    // Track where the stored top-left corner maps, as an EXIF orientation group element.
    let rot = match rotation_ccw_quarters % 4 {
        0 => 1,
        1 => 8,
        2 => 3,
        _ => 6,
    };
    match mirror_axis {
        None => rot,
        // axis 0: vertical axis (left-right flip); axis 1: horizontal axis (top-bottom flip).
        Some(axis) => {
            let flip = if axis == 0 { 2 } else { 4 };
            compose(rot, flip)
        }
    }
}

/// The orientation equivalent to applying `first`, then `second`.
pub(crate) fn compose(first: u8, second: u8) -> u8 {
    // Represent each orientation by where it sends the unit square's corner (x, y) under
    // (transpose?, flip_x, flip_y) in that order; compose by brute force on a 2×3 probe.
    let probe = [1u8, 2, 3, 4, 5, 6];
    let once = apply::<u8, 1>(&probe, 3, 2, first);
    let twice = apply::<u8, 1>(&once.0, once.1, once.2, second);
    for candidate in 1..=8 {
        let direct = apply::<u8, 1>(&probe, 3, 2, candidate);
        if direct == twice {
            return candidate;
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    // 3×2 image:  a b c
    //             d e f
    const SRC: [u8; 6] = *b"abcdef";

    fn run(o: u8) -> (String, u32, u32) {
        let (v, w, h) = apply::<u8, 1>(&SRC, 3, 2, o);
        (String::from_utf8(v).unwrap(), w, h)
    }

    #[test]
    fn all_exif_orientations() {
        assert_eq!(run(1), ("abcdef".into(), 3, 2));
        assert_eq!(run(2), ("cbafed".into(), 3, 2));
        assert_eq!(run(3), ("fedcba".into(), 3, 2));
        assert_eq!(run(4), ("defabc".into(), 3, 2));
        assert_eq!(run(5), ("adbecf".into(), 2, 3));
        // 6: rotate 90° clockwise.
        assert_eq!(run(6), ("daebfc".into(), 2, 3));
        assert_eq!(run(7), ("fcebda".into(), 2, 3));
        // 8: rotate 90° counter-clockwise.
        assert_eq!(run(8), ("cfbead".into(), 2, 3));
    }

    #[test]
    fn heif_transforms_map_to_exif() {
        assert_eq!(from_heif(0, None), 1);
        assert_eq!(from_heif(1, None), 8);
        assert_eq!(from_heif(2, None), 3);
        assert_eq!(from_heif(3, None), 6);
        assert_eq!(from_heif(0, Some(0)), 2);
        assert_eq!(from_heif(0, Some(1)), 4);
        assert_eq!(compose(6, 8), 1);
        assert_eq!(compose(3, 3), 1);
    }
}
