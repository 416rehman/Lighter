//! TIFF: lossless re-coding of every page as Deflate with the horizontal predictor, keeping the
//! smaller of the new and original data per page, plus metadata removal.

use lighter_plugin_sdk::CodecError;
use lighter_plugin_sdk::common::MetadataMode;

use crate::container::tiff::{self as container, Layout, Tiff};
use crate::decode::{tiff_decoder, tiff_samples};

/// Outcome of re-coding a TIFF.
pub(crate) struct Recoded {
    pub data: Vec<u8>,
    pub pages: usize,
    pub recoded_pages: usize,
}

/// Re-codes `data`. `level` is the libdeflate level (1-12); `on_page` reports progress and
/// polls cancellation.
pub(crate) fn recompress(
    data: &[u8],
    mode: MetadataMode,
    level: i32,
    on_page: &mut dyn FnMut(usize, usize) -> Result<(), CodecError>,
) -> Result<Recoded, CodecError> {
    let mut tiff = Tiff::parse(data)?;
    if mode == MetadataMode::Strip {
        container::strip_metadata(&mut tiff);
    }
    let big = tiff.big_endian;
    let pages = tiff.pages.len();
    let mut decoder = tiff_decoder(data)?;
    let deflate = |raw: &[u8]| super::zlib(raw, level);
    let mut recoded_pages = 0;
    for i in 0..pages {
        on_page(i, pages)?;
        let page = &tiff.pages[i];
        let compression = layout_uint(page, container::TAG_COMPRESSION, big).unwrap_or(1);
        let planar = page.ifd.uint(container::TAG_PLANAR, big).unwrap_or(1);
        let photometric = page.ifd.uint(container::TAG_PHOTOMETRIC, big).unwrap_or(1);
        let Some(layout) = Layout::of(page, big) else { continue };
        if !container::is_lossless_compression(compression) || planar != 1 || photometric == 6 || layout.bits > 32 {
            continue;
        }
        crate::limits::check_dimensions(layout.width, layout.height)?;
        if i > 0 && decoder.seek_to_image(i).is_err() {
            break;
        }
        // Pages the decoder cannot read are carried over unchanged.
        let Ok(result) = decoder.read_image() else { continue };
        let samples = tiff_samples(result);
        if samples.len() != layout.row_bytes() * layout.height as usize {
            continue;
        }
        let candidate = container::recode_page(page, layout, &samples, big, &deflate)?;
        let old: usize = page.chunks.iter().map(Vec::len).sum();
        let new: usize = candidate.chunks.iter().map(Vec::len).sum();
        if new < old {
            tiff.pages[i] = candidate;
            recoded_pages += 1;
        }
    }
    Ok(Recoded { data: tiff.write()?, pages, recoded_pages })
}

/// A single-page TIFF of `img` (RGB, or RGBA with unassociated alpha), Deflate with predictor.
/// An `orientation` other than 1 is written as the page's Orientation tag (pixels as stored).
pub(crate) fn encode_rgba(
    img: &image::RgbaImage,
    icc: Option<&[u8]>,
    orientation: u8,
    level: i32,
) -> Result<Vec<u8>, CodecError> {
    use container::{Entry, Ifd, Page};
    let (w, h) = img.dimensions();
    let alpha = crate::raster::has_alpha(img);
    let samples: u16 = if alpha { 4 } else { 3 };
    let pixels: Vec<u8> = if alpha {
        img.as_raw().clone()
    } else {
        img.as_raw().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect()
    };
    let mut ifd = Ifd::default();
    ifd.set(Entry::long(container::TAG_WIDTH, &[w], false));
    ifd.set(Entry::long(container::TAG_HEIGHT, &[h], false));
    ifd.set(Entry::short(container::TAG_BITS_PER_SAMPLE, &vec![8; usize::from(samples)], false));
    ifd.set(Entry::short(container::TAG_PHOTOMETRIC, &[2], false));
    ifd.set(Entry::short(container::TAG_SAMPLES_PER_PIXEL, &[samples], false));
    if alpha {
        ifd.set(Entry::short(container::TAG_EXTRA_SAMPLES, &[2], false));
    }
    if let Some(icc) = icc {
        ifd.set(Entry::undefined(container::TAG_ICC, icc));
    }
    if (2..=8).contains(&orientation) {
        ifd.set(Entry::short(container::TAG_ORIENTATION, &[u16::from(orientation)], false));
    }
    let page = Page { ifd, layout: Vec::new(), chunks: Vec::new() };
    let layout = Layout { width: w, height: h, samples, bits: 8, sample_format: 1 };
    let deflate = |raw: &[u8]| super::zlib(raw, level);
    let page = container::recode_page(&page, layout, &pixels, false, &deflate)?;
    Tiff { big_endian: false, bigtiff: false, pages: vec![page] }.write()
}

fn layout_uint(page: &container::Page, tag: u16, big: bool) -> Option<u64> {
    page.layout
        .iter()
        .find(|e| e.tag == tag)
        .and_then(|e| e.uints(big).first().copied())
        .or_else(|| page.ifd.uint(tag, big))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::tiff::{Entry, tests::rgb_tiff};

    #[test]
    fn recompresses_uncompressed_pages_losslessly() {
        let (w, h) = (64u32, 48u32);
        let pixels: Vec<u8> = (0..w * h * 3).map(|i| ((i / 3) % w) as u8).collect();
        for big in [false, true] {
            let src = rgb_tiff(w, h, big, &pixels, vec![Entry::undefined(container::TAG_XMP, b"<xmp/>")]);
            let out = recompress(&src, MetadataMode::Strip, 9, &mut |_, _| Ok(())).unwrap();
            assert_eq!(out.recoded_pages, 1);
            assert!(out.data.len() < src.len() / 3, "{} vs {}", out.data.len(), src.len());
            let mut dec = tiff_decoder(&out.data).unwrap();
            assert_eq!(tiff_samples(dec.read_image().unwrap()), pixels);
            let parsed = Tiff::parse(&out.data).unwrap();
            assert!(parsed.pages[0].ifd.get(container::TAG_XMP).is_none());
        }
    }

    #[test]
    fn cancellation_stops_between_pages() {
        let src = rgb_tiff(8, 8, false, &[0; 8 * 8 * 3], Vec::new());
        let err = recompress(&src, MetadataMode::Keep, 6, &mut |_, _| Err(CodecError::Cancelled)).err().unwrap();
        assert!(matches!(err, CodecError::Cancelled));
    }
}
